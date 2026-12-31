import contextlib
import io
import os
import sqlite3
import sys
from dataclasses import replace
from types import SimpleNamespace

import pytest
from musefs_common import (
    MAX_TAG_VALUE_LEN,
    SCAN_TIMEOUT_SECONDS,
    ArtImage,
    ScanError,
    ScanResult,
    connect,
    path_param,
    path_value,
    realpath_key,
    track_id_for_path,
)
from musefs_common.contract import normalize_rows
from musefs_common.errors import SchemaMismatch
from musefs_common.schema import SCHEMA_SQL
from musefs_common.store import (
    merge_tags,
    replace_tags,
    replace_track_art,
    tags_for_track,
    track_ids_by_tag,
    upsert_art,
)

from musefs_lidarr.errors import ConfigError, LidarrApiError
from musefs_lidarr.events import EventType, LidarrEvent
from musefs_lidarr.import_link import LinkMode
from musefs_lidarr.mapping import (
    MANAGED_KEY,
    MANAGED_VALUE,
    Use,
    records_for_paths,
    written_value,
)
from musefs_lidarr.ownership import TagMode, as_before_2_0_0, as_scanned, note_written, read_track
from musefs_lidarr.sync import (
    LidarrStats,
    SyncConfig,
    _collect_album_art,
    collect_artist_payloads,
    collect_event_payloads,
    config_from_env,
    managed_rows,
    prune_deleted,
    prune_superseded,
    scan_if_enabled,
    sync_event_with_payloads,
    sync_records,
    sync_rename_prune,
)


class FakeClient:
    def __init__(self, *, track_files, tracks, albums, artists, art=None):
        self.track_file_calls = []
        self.track_calls = []
        self.artist_calls = []
        self.album_calls = []
        self.media_cover_calls = []
        self._track_files = track_files
        self._tracks = tracks
        self._albums = {album["id"]: album for album in albums}
        self._artists = {artist["id"]: artist for artist in artists}
        self._art = art or {}

    def media_cover(self, url):
        self.media_cover_calls.append(url)
        return self._art[url]

    def track_files(self, **kwargs):
        self.track_file_calls.append(kwargs)
        return self._track_files

    def tracks(self, **kwargs):
        self.track_calls.append(kwargs)
        return self._tracks

    def album(self, album_id):
        self.album_calls.append(album_id)
        return self._albums[album_id]

    def artists(self):
        return list(self._artists.values())

    def artist(self, artist_id):
        self.artist_calls.append(artist_id)
        return self._artists[artist_id]


def test_config_from_env_takes_a_tilde_for_the_home_folder(monkeypatch):
    """What sets the environment need not be a shell. A plain program name stays one, to be
    looked up on `$PATH` (#992)."""
    monkeypatch.setenv("HOME", "/home/someone")

    config = config_from_env({"MUSEFS_DB": "~/musefs.db", "MUSEFS_BIN": "~/.cargo/bin/musefs"})
    assert config.db_path == "/home/someone/musefs.db"
    assert config.musefs_bin == "/home/someone/.cargo/bin/musefs"
    assert config_from_env({"MUSEFS_DB": "/a.db", "MUSEFS_BIN": "musefs"}).musefs_bin == "musefs"


def test_config_from_env_reads_required_values(tmp_path):
    config = config_from_env(
        {
            "MUSEFS_DB": str(tmp_path / "musefs.db"),
            "MUSEFS_BIN": "musefs-dev",
            "MUSEFS_LIDARR_AUTOSCAN": "0",
            "MUSEFS_LIDARR_LINK_MODE": "hardlink",
        }
    )

    assert config == SyncConfig(
        db_path=str(tmp_path / "musefs.db"),
        link_mode=LinkMode.HARDLINK,
        autoscan=False,
        musefs_bin="musefs-dev",
    )


def test_scan_if_enabled_skips_when_disabled(tmp_path):
    calls = []
    config = SyncConfig(
        db_path=str(tmp_path / "m.db"),
        link_mode=LinkMode.SYMLINK,
        autoscan=False,
    )

    scan_if_enabled(
        config=config,
        paths=["/music/a.flac"],
        runner=lambda *args, **kwargs: calls.append(args),
    )

    assert calls == []


@pytest.fixture
def a_file(tmp_path):
    path = tmp_path / "a.flac"
    path.touch()
    return path


def test_scan_if_enabled_calls_runner(tmp_path, a_file):
    calls = []
    config = SyncConfig(
        db_path=str(tmp_path / "m.db"),
        link_mode=LinkMode.SYMLINK,
        autoscan=True,
        musefs_bin="musefs-dev",
    )

    scan_if_enabled(
        config=config,
        paths=[str(a_file)],
        runner=lambda binary, db_path, targets, *, revalidate, timeout=None: calls.append(
            (binary, db_path, targets, revalidate)
        ),
    )

    # `scan` adds what is missing and leaves the rest; `revalidate` then re-probes
    # a file an upgrade replaced.
    db = str(tmp_path / "m.db")
    assert calls == [
        ("musefs-dev", db, [str(a_file)], False),
        ("musefs-dev", db, [str(a_file)], True),
    ]


def test_scan_if_enabled_passes_shared_timeout(tmp_path, a_file):
    timeouts = []
    config = SyncConfig(
        db_path=str(tmp_path / "m.db"),
        link_mode=LinkMode.SYMLINK,
        autoscan=True,
    )

    def fake_runner(binary, db_path, targets, *, revalidate, timeout=None):
        timeouts.append(timeout)

    scan_if_enabled(config=config, paths=[str(a_file)], runner=fake_runner)

    assert timeouts == [SCAN_TIMEOUT_SECONDS] * 2 == [600, 600]


def test_scan_if_enabled_warns_and_continues_on_partial_scan(tmp_path, a_file):
    """Exit 2 is a partial success: the batch committed, some file didn't parse.
    It must not abort the sync (#647)."""
    warnings = []
    config = SyncConfig(
        db_path=str(tmp_path / "m.db"),
        link_mode=LinkMode.SYMLINK,
        autoscan=True,
    )
    partial = ScanResult(
        binary="musefs",
        target=str(a_file),
        returncode=2,
        partial=True,
        stderr="skipping /music/a.flac: no parseable audio metadata",
    )

    scan_if_enabled(
        config=config,
        paths=[str(a_file)],
        runner=lambda *a, revalidate, **kw: None if revalidate else partial,
        warning_printer=lambda message, **kw: warnings.append(message),
    )

    assert len(warnings) == 1
    assert "musefs-lidarr-sync:" in warnings[0]
    assert "no parseable audio metadata" in warnings[0]


def test_scan_if_enabled_warns_and_continues_on_partial_revalidate(tmp_path, a_file):
    warnings = []
    config = SyncConfig(
        db_path=str(tmp_path / "m.db"),
        link_mode=LinkMode.HARDLINK,
        autoscan=True,
    )
    partial = ScanResult(
        binary="musefs",
        target=str(a_file),
        verb="revalidate",
        returncode=2,
        partial=True,
        stderr="skipping /music/a.flac: no parseable audio metadata",
    )

    scan_if_enabled(
        config=config,
        paths=[str(a_file)],
        runner=lambda *a, revalidate, **kw: partial if revalidate else None,
        warning_printer=lambda message, **kw: warnings.append(message),
    )

    assert len(warnings) == 1
    assert "musefs revalidate" in warnings[0]


def test_scan_if_enabled_is_quiet_on_a_clean_scan(tmp_path, a_file):
    warnings = []
    config = SyncConfig(
        db_path=str(tmp_path / "m.db"),
        link_mode=LinkMode.SYMLINK,
        autoscan=True,
    )
    clean = ScanResult(binary="musefs", target=str(a_file))

    scan_if_enabled(
        config=config,
        paths=[str(a_file)],
        runner=lambda *a, **kw: clean,
        warning_printer=lambda message, **kw: warnings.append(message),
    )

    assert warnings == []


def test_scan_if_enabled_scans_the_files_that_are_there(tmp_path, a_file, capsys):
    """``musefs`` stops at one that is not, and the rest would have no row."""
    config = SyncConfig(db_path=str(tmp_path / "m.db"), link_mode=LinkMode.SYMLINK)
    gone, scanned = str(tmp_path / "gone.flac"), []

    def runner(binary, db_path, targets, **kwargs):
        scanned.append(targets)

    scan_if_enabled(config=config, paths=[gone, str(a_file)], runner=runner)
    assert scanned == [[str(a_file)]] * 2
    assert f"skipped, not there: '{gone}'" in capsys.readouterr().err
    scan_if_enabled(config=config, paths=[gone], runner=runner)
    assert len(scanned) == 2


def _as_a_scan_leaves_it(db_path, path):
    now = os.stat(path)
    with contextlib.closing(connect(db_path)) as conn:
        conn.execute(
            "UPDATE tracks SET backing_size = ?, backing_mtime_ns = ?, backing_ctime_ns = ? "
            "WHERE backing_path = ?",
            (now.st_size, now.st_mtime_ns, now.st_ctime_ns, path_param(realpath_key(str(path)))),
        )
        conn.commit()


SKIPPED = {
    "gone": "not there",
    "in a folder that may not be entered": "cannot be read (Permission denied)",
    "not to be read": "cannot be read (Permission denied)",
    "damaged": "musefs could not take it in",
}


@pytest.mark.parametrize("how", SKIPPED)
@pytest.mark.parametrize("mode", list(TagMode))
@pytest.mark.parametrize("asked", ["for both", "for the other"])
def test_what_is_stored_of_a_file_that_cannot_be_scanned_stays(
    how, mode, asked, db_path, make_track, tmp_path, capsys
):
    """The sync said that it skips it, and gave it Lidarr's tags all the same, or noted the
    new release's ids for it."""
    if how not in ("gone", "damaged") and os.geteuid() == 0:
        pytest.skip("root may read everything")
    paths = {name: tmp_path / name / "a.flac" for name in ("here", "away")}
    files, ids = [], {}
    for n, (name, path) in enumerate(paths.items(), 1):
        path.parent.mkdir()
        path.write_bytes(b"")
        ids[name] = make_track(str(path))
        files.append({"id": n, "albumId": 20, "artistId": 10, "path": str(path)})

    def stored(name):
        with contextlib.closing(connect(db_path)) as conn:
            return tags_for_track(conn, ids[name])

    def sync(title, paths_now, scanner):
        return sync_event_with_payloads(
            config=SyncConfig(db_path=db_path, link_mode=LinkMode.SYMLINK, tags=mode),
            rows_before={},
            event=LidarrEvent(
                event_type=EventType.ALBUM_DOWNLOAD, raw_type="AlbumDownload", paths=paths_now
            ),
            track_files=files,
            tracks=[
                {"trackFileId": n, "title": title, "foreignTrackId": f"{title} {n}"}
                for n in (1, 2)
            ],
            albums_by_id={20: {"id": 20, "title": "Album", "foreignAlbumId": "group"}},
            artists_by_id={10: {"id": 10, "artistName": "Artist", "foreignArtistId": "artist"}},
            scanner=scanner,
        )

    def scans(_binary, _db, targets, **_kwargs):
        for target in targets:
            if how != "damaged" or target != str(paths["away"]) or not away:
                _as_a_scan_leaves_it(db_path, target)

    away = False
    with contextlib.closing(connect(db_path)) as conn:
        for track_id in ids.values():
            replace_tags(conn, track_id, [(MANAGED_KEY, MANAGED_VALUE)])
        conn.commit()
    # As it was written once, and nothing in the way.
    first = sync("Before", [str(path) for path in paths.values()], scans)
    before = stored("away")
    capsys.readouterr()

    away = True
    path = paths["away"]
    if how == "gone":
        path.unlink()
    elif how == "damaged":
        path.write_bytes(b"no song")
    elif how == "not to be read":
        path.chmod(0)
    else:
        path.parent.chmod(0)
    try:
        now = [str(paths["here"])] + ([str(path)] if asked == "for both" else [])
        stats = sync("After", now, scans)
    finally:
        path.parent.chmod(0o755)
    assert stored("away") == before
    err = capsys.readouterr().err
    if asked == "for both":
        assert stats.skipped == 1
        assert f"skipped, {SKIPPED[how]}: '{path}'" in err
    else:
        assert stats.skipped == 0
    if mode is TagMode.REPLACE:
        assert (first.synced, stats.synced) == (2, 1)
        assert ("title", "After") in [(tag.key, tag.value) for tag in stored("here")]


def test_no_file_is_opened_outside_of_a_scan(db_path, make_track, a_file, monkeypatch):
    """A read of a disk that hangs has no end, and the sync holds the lock on the store."""
    make_track(str(a_file))
    opened = []

    def refuse(path, *args, **kwargs):
        opened.append(path)
        raise AssertionError(path)

    def scan(_binary, _db, targets, **_kwargs):
        for target in targets:
            _as_a_scan_leaves_it(db_path, target)

    with monkeypatch.context() as patch:
        patch.setattr(os, "open", refuse)
        patch.setattr("builtins.open", refuse)
        stats = sync_event_with_payloads(
            config=SyncConfig(db_path=db_path, link_mode=LinkMode.SYMLINK, tags=TagMode.REPLACE),
            rows_before={},
            event=LidarrEvent(
                event_type=EventType.ALBUM_DOWNLOAD, raw_type="AlbumDownload", paths=[str(a_file)]
            ),
            track_files=[{"id": 1, "albumId": 20, "artistId": 10, "path": str(a_file)}],
            tracks=[{"trackFileId": 1, "title": "T"}],
            albums_by_id={20: {"id": 20, "title": "Album"}},
            artists_by_id={10: {"id": 10, "artistName": "Artist"}},
            scanner=scan,
        )
    assert (stats.synced, opened) == (1, [])


def test_an_album_that_is_new_to_an_unread_file_is_noted(db_path, make_track, tmp_path):
    """If not, an upgrade of the other album takes the row that this one uses."""
    path = str(tmp_path / "gone.flac")
    track_id = make_track(path)
    noted = [
        Use("first", "artist", 1, (), ("old",), False).mark(),
        Use("second", "artist", 1, (), ("old too",), True).mark(),
    ]
    with contextlib.closing(connect(db_path)) as conn:
        marks = [MANAGED_VALUE, *noted]
        replace_tags(conn, track_id, [(MANAGED_KEY, mark) for mark in marks])
        conn.commit()
    albums = {n: {"id": n, "foreignAlbumId": name} for n, name in ((2, "second"), (3, "third"))}
    sync_event_with_payloads(
        config=SyncConfig(db_path=db_path, link_mode=LinkMode.SYMLINK),
        rows_before={},
        event=LidarrEvent(
            event_type=EventType.ALBUM_DOWNLOAD, raw_type="AlbumDownload", paths=[path]
        ),
        track_files=[{"id": n, "albumId": n, "artistId": 10, "path": path} for n in albums],
        tracks=[{"trackFileId": n, "title": "T", "foreignTrackId": f"new {n}"} for n in albums],
        albums_by_id=albums,
        artists_by_id={10: {"id": 10, "foreignArtistId": "artist"}},
        scanner=lambda *_args, **_kwargs: None,
    )
    with contextlib.closing(connect(db_path)) as conn:
        uses = read_track(conn, track_id).uses
    assert {name: (use.tracks, use.left) for name, use in uses.items()} == {
        "first": (("old",), False),
        "second": (("old too",), False),
        "third": (("new 3",), False),
    }


def test_a_file_that_goes_while_it_is_scanned_does_not_stop_the_rest(tmp_path, a_file, capsys):
    config = SyncConfig(db_path=str(tmp_path / "s.db"), link_mode=LinkMode.SYMLINK)
    going = tmp_path / "going.flac"
    going.write_bytes(b"")
    calls = []

    def runner(_binary, _db, paths, *, revalidate, timeout):
        calls.append((list(paths), revalidate))
        going.unlink(missing_ok=True)
        if str(going) in paths:
            raise ScanError("failed", binary="musefs", target="2 target(s)", returncode=1)

    scan_if_enabled(config=config, paths=[str(going), a_file], runner=runner)
    assert calls == [([str(going), a_file], False), ([a_file], False), ([a_file], True)]
    assert "not there" in capsys.readouterr().err

    for kind in ("failed", "timeout", "not_found"):

        def broken(*_args, kind=kind, **_kwargs):
            raise ScanError(kind, binary="musefs", target="1 target(s)")

        with pytest.raises(ScanError):
            scan_if_enabled(config=config, paths=[a_file], runner=broken)


@pytest.mark.parametrize("how", ["event", "--all"])
def test_an_album_that_goes_while_lidarr_is_asked_does_not_stop_the_rest(
    how, sample_track_file, sample_track, sample_album, sample_artist, capsys
):
    gone = {**sample_track_file, "id": 31, "albumId": 21}
    client = FakeClient(
        track_files=[gone, sample_track_file],
        tracks=[sample_track],
        albums=[sample_album],
        artists=[sample_artist],
    )
    album, status = client.album, 404

    def answer(album_id):
        if album_id == 21:
            raise LidarrApiError("Lidarr API request failed", status=status)
        return album(album_id)

    client.album = answer
    event = LidarrEvent(event_type=EventType.RENAME, raw_type="Rename", artist_id=10)

    def collect():
        if how == "event":
            return collect_event_payloads(client=client, event=event)
        return collect_artist_payloads(client=client, artist_id=10)

    payloads = collect()
    assert payloads.track_files == [sample_track_file]
    assert payloads.paths == [sample_track_file["path"]]
    assert payloads.albums_by_id == {20: sample_album}
    assert "skipped album 21: it is no longer in Lidarr" in capsys.readouterr().err
    status = 500
    with pytest.raises(LidarrApiError):
        collect()


def test_sync_records_writes_tags(
    db_path, make_track, sample_track_file, sample_track, sample_album, sample_artist
):
    key = realpath_key(sample_track_file["path"])
    make_track(key)
    event = LidarrEvent(
        event_type=EventType.ALBUM_DOWNLOAD,
        raw_type="AlbumDownload",
        paths=[sample_track_file["path"]],
        artist_id=10,
        album_id=20,
    )
    config = SyncConfig(
        db_path=db_path, link_mode=LinkMode.SYMLINK, autoscan=False, tags=TagMode.REPLACE
    )

    stats = sync_records(
        config=config,
        event=event,
        track_files=[sample_track_file],
        tracks=[sample_track],
        albums_by_id={20: sample_album},
        artists_by_id={10: sample_artist},
    )

    assert stats.synced == 1
    conn = connect(db_path)
    try:
        rows = conn.execute("SELECT key, value FROM tags ORDER BY key, ordinal").fetchall()
        track = read_track(conn, track_id_for_path(conn, key))
    finally:
        conn.close()
    written = written_value(1, *track.digests())
    assert track.as_written
    # The whole row set: a dropped artist or MBID row, a missing ownership
    # marker, or an album-level tag repeated per track (#539) all fail this.
    assert normalize_rows(rows) == {
        "title": ["Wildlife Analysis"],
        "tracknumber": ["1"],
        "discnumber": ["1"],
        "musicbrainz_trackid": ["recording-mbid"],
        "musicbrainz_releasetrackid": ["track-mbid"],
        "artist": ["Boards of Canada"],
        "albumartist": ["Boards of Canada"],
        "album": ["Music Has the Right to Children"],
        "date": ["1998-04-20"],
        "musicbrainz_artistid": ["artist-mbid"],
        "musicbrainz_albumid": ["release-mbid"],
        "musicbrainz_releasegroupid": ["release-group-mbid"],
        "genre": ["Electronic", "IDM"],
        MANAGED_KEY: [
            MANAGED_VALUE,
            written,
            '["release-group-mbid","artist-mbid",1,["recording-mbid"],["track-mbid"],false]',
        ],
    }


def test_sync_records_counts_and_logs_missing_row_as_skipped(
    db_path, sample_track_file, sample_track, sample_album, sample_artist, capsys
):
    event = LidarrEvent(
        event_type=EventType.ALBUM_DOWNLOAD,
        raw_type="AlbumDownload",
        paths=[sample_track_file["path"]],
        artist_id=10,
        album_id=20,
    )
    config = SyncConfig(
        db_path=db_path, link_mode=LinkMode.SYMLINK, autoscan=False, tags=TagMode.REPLACE
    )

    stats = sync_records(
        config=config,
        event=event,
        track_files=[sample_track_file],
        tracks=[sample_track],
        albums_by_id={20: sample_album},
        artists_by_id={10: sample_artist},
    )

    assert stats.synced == 0
    assert stats.skipped == 1
    captured = capsys.readouterr()
    assert realpath_key(sample_track_file["path"]) in captured.err
    assert "no matching musefs track row after scan" in captured.err


def test_sync_records_logs_mapping_skipped_path(db_path, sample_track_file, capsys):
    missing_path = sample_track_file["path"].replace("01 - Wildlife Analysis", "02 - Missing")
    event = LidarrEvent(
        event_type=EventType.ALBUM_DOWNLOAD,
        raw_type="AlbumDownload",
        paths=[missing_path],
        artist_id=10,
        album_id=20,
    )
    config = SyncConfig(
        db_path=db_path, link_mode=LinkMode.SYMLINK, autoscan=False, tags=TagMode.REPLACE
    )

    stats = sync_records(
        config=config,
        event=event,
        track_files=[],
        tracks=[],
        albums_by_id={},
        artists_by_id={},
    )

    assert stats.synced == 0
    assert stats.skipped == 1
    captured = capsys.readouterr()
    assert missing_path in captured.err
    assert "no matching Lidarr track file" in captured.err


def test_sync_records_logs_invalid_record(
    db_path, make_track, sample_track_file, sample_track, sample_album, sample_artist, capsys
):
    key = realpath_key(sample_track_file["path"])
    make_track(key)
    # One byte over the store's tags.value cap, taken from the contract rather
    # than written out: the cap moved once already (#644) and a literal here
    # silently stops testing anything the moment it moves again.
    bad_track = {**sample_track, "title": "x" * (MAX_TAG_VALUE_LEN + 1)}
    event = LidarrEvent(
        event_type=EventType.ALBUM_DOWNLOAD,
        raw_type="AlbumDownload",
        paths=[sample_track_file["path"]],
        artist_id=10,
        album_id=20,
    )
    config = SyncConfig(
        db_path=db_path, link_mode=LinkMode.SYMLINK, autoscan=False, tags=TagMode.REPLACE
    )

    stats = sync_records(
        config=config,
        event=event,
        track_files=[sample_track_file],
        tracks=[bad_track],
        albums_by_id={20: sample_album},
        artists_by_id={10: sample_artist},
    )

    assert stats.synced == 0
    assert stats.skipped_invalid == 1
    captured = capsys.readouterr()
    assert key in captured.err
    assert "invalid" in captured.err.lower()


def test_sync_event_with_payloads_scans_then_syncs(
    db_path, make_track, sample_track_file, sample_track, sample_album, sample_artist, monkeypatch
):
    key = realpath_key(sample_track_file["path"])
    make_track(key)
    event = LidarrEvent(
        event_type=EventType.ALBUM_DOWNLOAD,
        raw_type="AlbumDownload",
        paths=[sample_track_file["path"]],
        artist_id=10,
        album_id=20,
        previous_paths=["/old/01 - Wildlife Analysis.flac"],
    )
    config = SyncConfig(
        db_path=db_path,
        link_mode=LinkMode.SYMLINK,
        autoscan=True,
        musefs_bin="musefs-dev",
        tags=TagMode.REPLACE,  # the row was there before, and this scan tells nothing of it
    )
    calls = []

    def fake_scan(binary, db_path_arg, targets, *, revalidate, timeout=None):
        calls.append(("revalidate" if revalidate else "scan", binary, db_path_arg, targets))
        for target in targets:
            _as_a_scan_leaves_it(db_path_arg, target)

    def fake_prune(*, config, event, **_payloads):
        calls.append(("prune", config, event.previous_paths))
        return 0

    monkeypatch.setattr("musefs_lidarr.sync.sync_rename_prune", fake_prune)

    stats = sync_event_with_payloads(
        config=config,
        rows_before={},
        event=event,
        track_files=[sample_track_file],
        tracks=[sample_track],
        albums_by_id={20: sample_album},
        artists_by_id={10: sample_artist},
        scanner=fake_scan,
    )

    assert stats.synced == 1
    assert calls[0] == ("scan", "musefs-dev", db_path, [sample_track_file["path"]])
    assert calls[1] == ("revalidate", "musefs-dev", db_path, [sample_track_file["path"]])
    assert calls[2] == ("prune", config, ["/old/01 - Wildlife Analysis.flac"])


def test_collect_event_payloads_queries_by_album_when_available(
    sample_track_file, sample_track, sample_album, sample_artist
):
    client = FakeClient(
        track_files=[sample_track_file],
        tracks=[sample_track],
        albums=[sample_album],
        artists=[sample_artist],
    )
    event = LidarrEvent(
        event_type=EventType.ALBUM_DOWNLOAD,
        raw_type="AlbumDownload",
        paths=[sample_track_file["path"]],
        artist_id=10,
        album_id=20,
    )

    payloads = collect_event_payloads(client=client, event=event)

    assert client.track_file_calls == [{"album_id": 20}]
    assert client.track_calls == [{"album_id": 20}]
    assert payloads.track_files == [sample_track_file]
    assert payloads.tracks == [sample_track]
    assert payloads.albums_by_id == {20: sample_album}
    assert payloads.artists_by_id == {10: sample_artist}


def test_collect_event_payloads_fetches_all_albums_for_artist_rename(
    sample_track_file, sample_track, sample_album, sample_artist, tmp_path
):
    second_album = dict(sample_album, id=21, title="Geogaddi")
    second_path = tmp_path / "library" / "02 - Second.flac"
    second_path.write_bytes(b"audio")
    second_track_file = dict(
        sample_track_file,
        id=31,
        albumId=21,
        path=str(second_path),
    )
    second_track = dict(
        sample_track,
        id=41,
        albumId=21,
        trackFileId=31,
        title="Ready Lets Go",
    )
    client = FakeClient(
        track_files=[sample_track_file, second_track_file],
        tracks=[sample_track, second_track],
        albums=[sample_album, second_album],
        artists=[sample_artist],
    )
    event = LidarrEvent(
        event_type=EventType.RENAME,
        raw_type="Rename",
        paths=[sample_track_file["path"], second_track_file["path"]],
        artist_id=10,
    )

    payloads = collect_event_payloads(client=client, event=event)

    assert client.track_file_calls == [{"artist_id": 10}]
    assert client.track_calls == [{"artist_id": 10}]
    assert payloads.albums_by_id == {20: sample_album, 21: second_album}
    assert payloads.artists_by_id == {10: sample_artist}


def test_collect_artist_payloads_asks_for_one_artist(
    sample_track_file, sample_track, sample_album, sample_artist
):
    client = FakeClient(
        track_files=[sample_track_file],
        tracks=[sample_track],
        albums=[sample_album],
        artists=[sample_artist],
    )

    payloads = collect_artist_payloads(client=client, artist_id=10)

    assert client.track_file_calls == [{"artist_id": 10}]
    assert client.track_calls == [{"artist_id": 10}]
    assert payloads.track_files == [sample_track_file]
    assert payloads.tracks == [sample_track]
    assert payloads.paths == [sample_track_file["path"]]
    assert payloads.albums_by_id == {20: sample_album}
    assert payloads.artists_by_id == {10: sample_artist}


def test_sync_records_writes_album_art(
    db_path, make_track, sample_track_file, sample_track, sample_album, sample_artist
):
    key = realpath_key(sample_track_file["path"])
    make_track(key)
    event = LidarrEvent(
        event_type=EventType.ALBUM_DOWNLOAD,
        raw_type="AlbumDownload",
        paths=[sample_track_file["path"]],
        artist_id=10,
        album_id=20,
    )
    config = SyncConfig(
        db_path=db_path, link_mode=LinkMode.SYMLINK, autoscan=False, tags=TagMode.REPLACE
    )
    art = ArtImage(data=b"\xff\xd8\xff\xe0cover", mime="image/jpeg")

    stats = sync_records(
        config=config,
        event=event,
        track_files=[sample_track_file],
        tracks=[sample_track],
        albums_by_id={20: sample_album},
        artists_by_id={10: sample_artist},
        art_by_album_id={20: art},
    )

    assert stats.art_linked == 1
    conn = connect(db_path)
    try:
        rows = conn.execute(
            "SELECT a.data, ta.mime, ta.picture_type, ta.description, ta.ordinal, "
            "ta.width, ta.height, ta.depth, ta.colors FROM track_art ta "
            "JOIN art a ON a.id = ta.art_id"
        ).fetchall()
    finally:
        conn.close()
    assert rows == [(b"\xff\xd8\xff\xe0cover", "image/jpeg", 3, "", 0, None, None, 0, 0)]


def test_collect_event_payloads_fetches_album_art(
    sample_track_file, sample_track, sample_album, sample_artist
):
    album = dict(
        sample_album,
        images=[{"coverType": "cover", "url": "/MediaCover/Albums/20/cover.jpg"}],
    )
    client = FakeClient(
        track_files=[sample_track_file],
        tracks=[sample_track],
        albums=[album],
        artists=[sample_artist],
        art={"/MediaCover/Albums/20/cover.jpg": b"\xff\xd8\xff\xe0cover"},
    )
    event = LidarrEvent(
        event_type=EventType.ALBUM_DOWNLOAD,
        raw_type="AlbumDownload",
        paths=[sample_track_file["path"]],
        artist_id=10,
        album_id=20,
    )

    payloads = collect_event_payloads(client=client, event=event)

    assert client.media_cover_calls == ["/MediaCover/Albums/20/cover.jpg"]
    art = payloads.art_by_album_id[20]
    assert art.data == b"\xff\xd8\xff\xe0cover"
    assert art.mime == "image/jpeg"


def test_collect_event_payloads_skips_album_without_art(
    sample_track_file, sample_track, sample_album, sample_artist
):
    client = FakeClient(
        track_files=[sample_track_file],
        tracks=[sample_track],
        albums=[sample_album],
        artists=[sample_artist],
    )
    event = LidarrEvent(
        event_type=EventType.ALBUM_DOWNLOAD,
        raw_type="AlbumDownload",
        paths=[sample_track_file["path"]],
        artist_id=10,
        album_id=20,
    )

    payloads = collect_event_payloads(client=client, event=event)

    assert client.media_cover_calls == []
    assert payloads.art_by_album_id == {}


def test_collect_album_art_logs_and_skips_fetch_failure(sample_album, sample_artist, capsys):
    album = dict(
        sample_album,
        images=[{"coverType": "cover", "url": "/MediaCover/Albums/20/cover.jpg"}],
    )

    class FailingClient:
        def media_cover(self, url):
            raise LidarrApiError("boom")

    result = _collect_album_art(FailingClient(), {20: album})

    assert result == {}
    err = capsys.readouterr().err
    assert "album 20 (Music Has the Right to Children): boom" in err


# The second is where versions before 2.0.0 put the release group.
@pytest.mark.parametrize("album_key", ["musicbrainz_releasegroupid", "musicbrainz_albumid"])
def test_prune_deleted_album_removes_matching_rows(db_path, tmp_path, album_key):
    from musefs_common import connect
    from musefs_common.store import replace_tags

    from musefs_lidarr.events import EventType, LidarrEvent
    from musefs_lidarr.import_link import LinkMode
    from musefs_lidarr.mapping import MANAGED_KEY, MANAGED_VALUE
    from musefs_lidarr.sync import SyncConfig, prune_deleted

    backing = tmp_path / "a.flac"
    backing.write_bytes(b"audio")  # backing file stays on disk

    conn = connect(db_path)
    try:
        a = conn.execute(
            "INSERT INTO tracks (backing_path, format, audio_offset, audio_length, "
            "backing_size, backing_mtime_ns, updated_at) VALUES (?, 'flac', 0, 0, 0, 0, 0)",
            (path_param(str(backing)),),
        ).lastrowid
        b = conn.execute(
            "INSERT INTO tracks (backing_path, format, audio_offset, audio_length, "
            "backing_size, backing_mtime_ns, updated_at) VALUES (?, 'flac', 0, 0, 0, 0, 0)",
            (path_param("/m/b.flac"),),
        ).lastrowid
        replace_tags(conn, a, [(album_key, "rg-1"), (MANAGED_KEY, MANAGED_VALUE)])
        replace_tags(conn, b, [(album_key, "rg-2"), (MANAGED_KEY, MANAGED_VALUE)])
        conn.commit()
    finally:
        conn.close()

    config = SyncConfig(db_path=db_path, link_mode=LinkMode.SYMLINK)
    event = LidarrEvent(
        event_type=EventType.ALBUM_DELETED, raw_type="AlbumDeleted", album_mbid="rg-1"
    )
    pruned = prune_deleted(config=config, event=event, files_now=[])

    assert pruned == 1
    assert backing.exists()  # invariant: backing bytes untouched
    conn = connect(db_path)
    try:
        ids = {row[0] for row in conn.execute("SELECT id FROM tracks")}
        assert ids == {b}
    finally:
        conn.close()


def test_prune_deleted_artist_removes_all_artist_rows(db_path):
    from musefs_common import connect
    from musefs_common.store import replace_tags

    from musefs_lidarr.events import EventType, LidarrEvent
    from musefs_lidarr.import_link import LinkMode
    from musefs_lidarr.mapping import MANAGED_KEY, MANAGED_VALUE
    from musefs_lidarr.sync import SyncConfig, prune_deleted

    conn = connect(db_path)
    try:
        ids = []
        for i, art in enumerate(["art-1", "art-1", "art-2"]):
            tid = conn.execute(
                "INSERT INTO tracks (backing_path, format, audio_offset, audio_length, "
                "backing_size, backing_mtime_ns, updated_at) VALUES (?, 'flac', 0, 0, 0, 0, 0)",
                (path_param(f"/m/{i}.flac"),),
            ).lastrowid
            replace_tags(conn, tid, [("musicbrainz_artistid", art), (MANAGED_KEY, MANAGED_VALUE)])
            ids.append(tid)
        conn.commit()
    finally:
        conn.close()

    config = SyncConfig(db_path=db_path, link_mode=LinkMode.SYMLINK)
    event = LidarrEvent(
        event_type=EventType.ARTIST_DELETED, raw_type="ArtistDeleted", artist_mbid="art-1"
    )
    assert prune_deleted(config=config, event=event, files_now=[]) == 2
    conn = connect(db_path)
    try:
        survivors = {row[0] for row in conn.execute("SELECT id FROM tracks")}
    finally:
        conn.close()
    assert survivors == {ids[2]}  # the other artist's track, not any two rows


def test_prune_deleted_spares_unmanaged_scanner_seeded_mbid(db_path):
    # A track that carries the deleted album's MBID only from its own native
    # tags (scanner-seeded, never managed by Lidarr) must survive a Lidarr
    # delete event — prune_deleted is scoped to the ownership marker (#546).
    from musefs_common import connect
    from musefs_common.store import replace_tags

    from musefs_lidarr.events import EventType, LidarrEvent
    from musefs_lidarr.import_link import LinkMode
    from musefs_lidarr.mapping import MANAGED_KEY, MANAGED_VALUE
    from musefs_lidarr.sync import SyncConfig, prune_deleted

    conn = connect(db_path)
    try:
        managed = conn.execute(
            "INSERT INTO tracks (backing_path, format, audio_offset, audio_length, "
            "backing_size, backing_mtime_ns, updated_at) VALUES (CAST('/m/managed.flac' AS BLOB), 'flac', "
            "0, 0, 0, 0, 0)"
        ).lastrowid
        unmanaged = conn.execute(
            "INSERT INTO tracks (backing_path, format, audio_offset, audio_length, "
            "backing_size, backing_mtime_ns, updated_at) VALUES (CAST('/m/unmanaged.flac' AS BLOB), 'flac', "
            "0, 0, 0, 0, 0)"
        ).lastrowid
        replace_tags(
            conn, managed, [("musicbrainz_albumid", "rg-1"), (MANAGED_KEY, MANAGED_VALUE)]
        )
        replace_tags(conn, unmanaged, [("musicbrainz_albumid", "rg-1")])  # no marker
        conn.commit()
    finally:
        conn.close()

    config = SyncConfig(db_path=db_path, link_mode=LinkMode.SYMLINK)
    event = LidarrEvent(
        event_type=EventType.ALBUM_DELETED, raw_type="AlbumDeleted", album_mbid="rg-1"
    )

    assert prune_deleted(config=config, event=event, files_now=[]) == 1
    conn = connect(db_path)
    try:
        ids = {row[0] for row in conn.execute("SELECT id FROM tracks")}
        assert ids == {unmanaged}  # only the Lidarr-managed row was deleted
    finally:
        conn.close()


def test_prune_deleted_refuses_on_schema_mismatch(db_path):
    # The most dangerous (row-removing) path must honour the schema guard: an
    # out-of-date plugin must not mass-delete a store it cannot understand (#545).
    import pytest
    from musefs_common import connect
    from musefs_common.errors import SchemaMismatch
    from musefs_common.store import replace_tags

    from musefs_lidarr.events import EventType, LidarrEvent
    from musefs_lidarr.import_link import LinkMode
    from musefs_lidarr.mapping import MANAGED_KEY, MANAGED_VALUE
    from musefs_lidarr.sync import SyncConfig, prune_deleted

    conn = connect(db_path)
    try:
        tid = conn.execute(
            "INSERT INTO tracks (backing_path, format, audio_offset, audio_length, "
            "backing_size, backing_mtime_ns, updated_at) VALUES (CAST('/m/a.flac' AS BLOB), 'flac', "
            "0, 0, 0, 0, 0)"
        ).lastrowid
        replace_tags(conn, tid, [("musicbrainz_albumid", "rg-1"), (MANAGED_KEY, MANAGED_VALUE)])
        conn.execute("PRAGMA user_version = 99999")  # diverged schema
        conn.commit()
    finally:
        conn.close()

    config = SyncConfig(db_path=db_path, link_mode=LinkMode.SYMLINK)
    event = LidarrEvent(
        event_type=EventType.ALBUM_DELETED, raw_type="AlbumDeleted", album_mbid="rg-1"
    )
    with pytest.raises(SchemaMismatch):
        prune_deleted(config=config, event=event, files_now=[])

    conn = connect(db_path)
    try:
        assert conn.execute("SELECT COUNT(*) FROM tracks").fetchone()[0] == 1
    finally:
        conn.close()


@pytest.fixture
def upgrade(db_path, tmp_path, sample_album, sample_artist):
    """An album whose one track was synced from ``old`` and now from ``new``, each
    a download behind the library's symlink."""
    library = tmp_path / "library"
    library.mkdir()
    link = library / "01.flac"
    track = {
        "id": 40,
        "trackFileId": 30,
        "foreignTrackId": "track-mbid",
        "foreignRecordingId": "recording-mbid",
        "title": "Wildlife Analysis",
    }

    class Upgrade:
        config = SyncConfig(db_path=db_path, link_mode=LinkMode.SYMLINK)

        def __init__(self):
            self.link = link
            self.tracks = [track]
            self.albums = {20: sample_album}
            self.artists = {10: sample_artist}
            self.art = {}

        def add_row(self, name):
            path = tmp_path / name
            path.write_bytes(os.fsencode(name))
            self.scan(None, db_path, [path])
            return path

        def scan(self, _binary, db, targets, *, revalidate=False, timeout=None):
            """As ``musefs`` does, of files that have no tags."""
            conn = sqlite3.connect(db)
            try:
                if db != db_path:
                    conn.executescript(SCHEMA_SQL)
                for target in targets:
                    path, now = os.path.realpath(target), os.stat(target)
                    row = (now.st_size, now.st_mtime_ns, now.st_ctime_ns)
                    row += (now.st_ino, path_param(path))
                    if track_id_for_path(conn, path) is None:
                        conn.execute(
                            "INSERT INTO tracks (format, audio_offset, audio_length, updated_at, "
                            "backing_size, backing_mtime_ns, backing_ctime_ns, backing_ino, "
                            "backing_path) VALUES ('flac', 0, 0, 0, ?, ?, ?, ?, ?)",
                            row,
                        )
                    elif revalidate:
                        conn.execute(
                            "UPDATE tracks SET backing_size = ?, backing_mtime_ns = ?, "
                            "backing_ctime_ns = ?, backing_ino = ? WHERE backing_path = ?",
                            row,
                        )
                conn.commit()
            finally:
                conn.close()

        def files(self):
            return [{"id": 30, "albumId": 20, "artistId": 10, "path": str(link)}]

        def sync(self, name):
            rows_before = managed_rows(self.config)
            path = tmp_path / name
            path.write_bytes(os.fsencode(name))
            link.unlink(missing_ok=True)
            link.symlink_to(path)
            files = self.files()
            return self.sync_files(files, rows_before) and path

        def sync_files(self, files, rows_before=None):
            return sync_event_with_payloads(
                config=self.config,
                rows_before=managed_rows(self.config) if rows_before is None else rows_before,
                event=LidarrEvent(
                    event_type=EventType.ALBUM_DOWNLOAD,
                    raw_type="AlbumDownload",
                    paths=[f["path"] for f in files],
                ),
                track_files=files,
                tracks=self.tracks,
                albums_by_id=self.albums,
                artists_by_id=self.artists,
                art_by_album_id=self.art,
                scanner=self.scan,
            )

        def tag(self, name, pairs, tracks=None):
            """With ``MANAGED`` among them it is as a sync leaves it, and not else."""
            conn = connect(db_path)
            try:
                track_id = track_id_for_path(conn, str(tmp_path / name))
                replace_tags(conn, track_id, pairs)
                if MANAGED in pairs and tracks != "not known":
                    count = tracks or read_track(conn, track_id).count
                    record = (MANAGED_KEY, written_value(count))
                    replace_tags(conn, track_id, [*pairs, record])
                    note_written(conn, track_id)
                conn.commit()
            finally:
                conn.close()

        def edit(self, name, pairs, delete=()):
            """As beets does, which leaves the marker."""
            conn = connect(db_path)
            try:
                merge_tags(conn, track_id_for_path(conn, str(tmp_path / name)), pairs, delete)
                conn.commit()
            finally:
                conn.close()

        def tags(self, name):
            conn = connect(db_path)
            try:
                track = read_track(conn, track_id_for_path(conn, str(tmp_path / name)))
                return dict(track.tags)
            finally:
                conn.close()

        def prune(self, **kw):
            args = {
                "config": self.config,
                "rows_before": managed_rows(self.config),
                "stats": LidarrStats(),
                "track_files": self.files(),
                "tracks": self.tracks,
                "albums_by_id": self.albums,
                "artists_by_id": self.artists,
                "scanner": self.scan,
            }
            return prune_superseded(**{**args, **kw})

        def cover(self, name, data=None):
            """The data of its pictures, after ``data`` has become the only one."""
            conn = connect(db_path)
            try:
                track_id = track_id_for_path(conn, str(tmp_path / name))
                if data is not None:
                    art = (upsert_art(conn, data), 3, "", "image/png")
                    replace_track_art(conn, track_id, [art])
                    conn.commit()
                rows = conn.execute(
                    "SELECT data FROM track_art JOIN art ON art.id = art_id WHERE track_id = ?",
                    (track_id,),
                )
                return [bytes(row[0]) for row in rows]
            finally:
                conn.close()

        def set(self, name, column, value):
            conn = connect(db_path)
            try:
                conn.execute(
                    f"UPDATE tracks SET {column} = ? WHERE backing_path = ?",
                    (value, path_param(str(tmp_path / name))),
                )
                conn.commit()
            finally:
                conn.close()

        def names(self):
            conn = connect(db_path)
            try:
                return sorted(
                    os.path.basename(path_value(raw))
                    for (raw,) in conn.execute("SELECT backing_path FROM tracks")
                )
            finally:
                conn.close()

    return Upgrade()


MANAGED = (MANAGED_KEY, MANAGED_VALUE)
OLD_TAGS = [
    ("musicbrainz_releasegroupid", "release-group-mbid"),
    ("musicbrainz_trackid", "recording-mbid"),
]


def test_an_upgrade_drops_the_old_downloads_row_and_keeps_its_file(upgrade, capsys):
    old = upgrade.sync("old.flac")
    assert upgrade.names() == ["old.flac"]
    upgrade.sync("new.flac")

    assert upgrade.names() == ["new.flac"]
    assert old.read_bytes() == b"old.flac"
    assert f"removed store row for {old}" in capsys.readouterr().err


def test_a_row_with_both_album_ids_alike_is_reported_once(upgrade, capsys):
    upgrade.sync("new.flac")
    upgrade.add_row("old.flac")
    upgrade.tag("old.flac", [*OLD_TAGS, ("musicbrainz_albumid", "release-group-mbid"), MANAGED])
    assert upgrade.prune() == 1
    assert capsys.readouterr().err.count("removed store row") == 1


def test_a_superseded_path_that_is_not_utf8_is_removed_too(upgrade, monkeypatch):
    upgrade.sync("new.flac")
    name = os.fsdecode(b"old\xff.flac")
    assert os.fsencode(name) == b"old\xff.flac"
    try:
        upgrade.add_row(name)
    except OSError as exc:
        pytest.skip(f"filesystem will not accept a non-UTF-8 filename: {exc}")
    upgrade.tag(name, [*OLD_TAGS, MANAGED])
    raw = io.BytesIO()
    monkeypatch.setattr(
        "sys.stderr", io.TextIOWrapper(raw, encoding="utf-8", errors="backslashreplace")
    )
    monkeypatch.setattr("sys.stdout", io.TextIOWrapper(io.BytesIO(), encoding="utf-8"))
    assert upgrade.prune() == 1
    sys.stderr.flush()
    assert name.encode("utf-8", errors="backslashreplace") in raw.getvalue()
    assert upgrade.names() == ["new.flac"]


@pytest.mark.parametrize(
    "old_tags",
    [
        [*OLD_TAGS, MANAGED],
        # Written before 2.0.0, which had these ids under the wrong names.
        [
            ("musicbrainz_albumid", "release-group-mbid"),
            ("musicbrainz_releasetrackid", "recording-mbid"),
            MANAGED,
        ],
        # Another release of the album: the recording is what stays the same.
        [*OLD_TAGS, ("musicbrainz_releasetrackid", "track-on-another-release"), MANAGED],
    ],
)
def test_superseded_rows_are_matched_by_either_id(upgrade, old_tags):
    upgrade.sync("new.flac")
    upgrade.add_row("old.flac")
    upgrade.tag("old.flac", old_tags)
    assert upgrade.prune() == 1
    assert upgrade.names() == ["new.flac"]


@pytest.mark.parametrize(
    "kept_tags",
    [
        pytest.param(OLD_TAGS, id="not written by this plugin"),
        pytest.param(
            [("musicbrainz_releasegroupid", "another"), OLD_TAGS[1], MANAGED], id="another album"
        ),
        pytest.param(
            [OLD_TAGS[0], ("musicbrainz_trackid", "another"), MANAGED],
            id="a track with no new file",
        ),
        pytest.param(
            [*OLD_TAGS, ("musicbrainz_trackid", "another"), MANAGED],
            id="one file for two tracks, one of them with no new file",
        ),
        pytest.param([OLD_TAGS[0], MANAGED], id="no ids to go by"),
        pytest.param(
            [
                *OLD_TAGS,
                ("musicbrainz_releasetrackid", "track-mbid"),
                ("musicbrainz_releasetrackid", "another"),
                MANAGED,
            ],
            id="one file for two tracks, one with no recording id and no new file",
        ),
    ],
)
def test_a_row_nothing_replaced_is_kept(upgrade, kept_tags):
    upgrade.sync("new.flac")
    upgrade.add_row("kept.flac")
    upgrade.tag("kept.flac", kept_tags)
    assert upgrade.prune() == 0
    assert upgrade.names() == ["kept.flac", "new.flac"]


def test_a_missing_library_tree_does_not_look_like_an_upgrade(upgrade):
    """With the links gone, every file Lidarr names resolves to its library path,
    which is no row's, so every row looks replaced by a file the store lacks."""
    upgrade.sync("only.flac")
    upgrade.link.unlink()
    assert upgrade.prune() == 0
    assert upgrade.names() == ["only.flac"]


def test_a_replacement_whose_file_is_gone_replaces_nothing(upgrade):
    """Its row outlives a deleted download, and the old file may still play."""
    new = upgrade.sync("new.flac")
    upgrade.add_row("old.flac")
    upgrade.tag("old.flac", [*OLD_TAGS, MANAGED])
    new.unlink()
    assert upgrade.prune() == 0
    assert upgrade.names() == ["new.flac", "old.flac"]


def test_a_file_that_two_track_files_share_replaces_nothing(upgrade):
    """It is not written either, since there is no telling whose tags it should have."""
    upgrade.sync("new.flac")
    upgrade.add_row("old.flac")
    upgrade.tag("old.flac", [*OLD_TAGS, MANAGED])
    twice = [*upgrade.files(), {**upgrade.files()[0], "id": 31}]
    assert upgrade.prune(track_files=twice) == 0
    assert upgrade.prune() == 1


@pytest.mark.parametrize(
    "tags",
    [
        [("musicbrainz_releasegroupid", "of another artist"), OLD_TAGS[1], MANAGED],
        [OLD_TAGS[0], ("musicbrainz_trackid", "another"), MANAGED],
        OLD_TAGS,
        [],
    ],
)
def test_a_file_whose_row_is_of_something_else_replaces_nothing(upgrade, tags):
    """Lidarr says that the track is on it, and the store does not: another artist has the
    file too, or the record was refused. The old row is the only one with the track."""
    upgrade.sync("new.flac")
    upgrade.add_row("old.flac")
    upgrade.tag("old.flac", [*OLD_TAGS, MANAGED])
    upgrade.tag("new.flac", tags)
    assert upgrade.prune() == 0
    assert upgrade.names() == ["new.flac", "old.flac"]
    upgrade.tag("new.flac", [*OLD_TAGS, ("musicbrainz_releasetrackid", "track-mbid"), MANAGED])
    assert upgrade.prune() == 1


def test_an_album_lidarr_has_no_files_for_is_left_alone(upgrade):
    upgrade.sync("only.flac")
    assert upgrade.prune(track_files=[]) == 0
    assert upgrade.names() == ["only.flac"]


@pytest.mark.parametrize("delete", ["upgrade", "album delete"])
def test_a_row_cannot_change_hands_while_it_is_being_deleted(upgrade, monkeypatch, delete):
    """Another tagger's sync drops the marker, so one landing between the marker
    being read and the delete would lose what it had just written."""
    upgrade.sync("new.flac")
    upgrade.add_row("old.flac")
    upgrade.tag("old.flac", [*OLD_TAGS, MANAGED])
    blocked = []

    read = {"upgrade": read_track, "album delete": track_ids_by_tag}[delete]

    def read_then_retag(conn, *args):
        found = read(conn, *args)
        if not conn.in_transaction:
            return found  # nothing is decided by it yet
        other = connect(upgrade.config.db_path)
        try:
            other.execute("PRAGMA busy_timeout = 0")
            other.execute("DELETE FROM tags WHERE key = ?", (MANAGED_KEY,))
            other.commit()
        except sqlite3.OperationalError as err:
            blocked.append(str(err))
        finally:
            other.close()
        return found

    monkeypatch.setattr(f"musefs_lidarr.sync.{read.__name__}", read_then_retag)
    if delete == "upgrade":
        assert upgrade.prune() == 1
    else:
        event = LidarrEvent(
            event_type=EventType.ALBUM_DELETED,
            raw_type="AlbumDeleted",
            album_mbid="release-group-mbid",
        )
        assert prune_deleted(config=upgrade.config, event=event, files_now=[]) == 2
    assert blocked
    assert set(blocked) == {"database is locked"}


def test_a_sync_with_old_payloads_keeps_a_row_written_since(upgrade):
    """A long ``--all`` asks Lidarr, then an upgrade event runs start to finish. The
    row it wrote is for a file the first sync's payloads do not have."""
    old = upgrade.sync("old.flac")
    rows_before = managed_rows(upgrade.config)
    payloads = [{"id": 30, "albumId": 20, "artistId": 10, "path": str(old)}]
    upgrade.add_row("new.flac")
    upgrade.tag("new.flac", [*OLD_TAGS, MANAGED])

    assert upgrade.prune(rows_before=rows_before, track_files=payloads) == 0
    assert upgrade.names() == ["new.flac", "old.flac"]
    # The payloads alone would have it go.
    assert upgrade.prune(track_files=payloads) == 1


def test_a_row_pointed_at_another_file_since_is_kept(upgrade):
    upgrade.sync("new.flac")
    old = upgrade.add_row("old.flac")
    upgrade.tag("old.flac", [*OLD_TAGS, MANAGED])
    rows_before = managed_rows(upgrade.config)
    conn = connect(upgrade.config.db_path)
    try:
        conn.execute(
            "UPDATE tracks SET backing_path = ? WHERE backing_path = ?",
            (path_param(f"{old}.moved"), path_param(str(old))),
        )
        conn.commit()
    finally:
        conn.close()
    assert upgrade.prune(rows_before=rows_before) == 0


@pytest.mark.parametrize("gone", ["marker", "album"])
def test_a_row_that_something_else_has_tagged_since_is_kept(upgrade, gone):
    upgrade.sync("new.flac")
    upgrade.add_row("old.flac")
    upgrade.tag("old.flac", [*OLD_TAGS, MANAGED])
    rows_before = managed_rows(upgrade.config)
    if gone == "marker":
        upgrade.tag("old.flac", OLD_TAGS)
    else:
        kept = [tag for tag in OLD_TAGS if tag[1] != "release-group-mbid"]
        assert len(kept) < len(OLD_TAGS)
        upgrade.tag("old.flac", [*kept, MANAGED])
    assert upgrade.prune(rows_before=rows_before) == 0
    assert upgrade.names() == ["new.flac", "old.flac"]


@pytest.mark.parametrize("made", ["absent", "empty"])
def test_managed_rows_before_the_first_scan(tmp_path, made):
    path = tmp_path / "musefs.db"
    if made == "empty":
        path.touch()
    config = SyncConfig(db_path=str(path), link_mode=LinkMode.SYMLINK)
    assert managed_rows(config) == {}
    assert path.exists() == (made == "empty")


def lidarr_pairs(upgrade):
    """The tags of the one track, as Lidarr has them now."""
    return lidarr_pairs_of(upgrade, upgrade.files()[0]["path"])


def lidarr_pairs_of(upgrade, path):
    records, _ = records_for_paths(
        paths=[str(path)],
        track_files=[{**upgrade.files()[0], "path": str(path)}],
        tracks=upgrade.tracks,
        albums_by_id=upgrade.albums,
        artists_by_id=upgrade.artists,
    )
    return [pair for pair in records[0].pairs if pair[0] != MANAGED_KEY]


def test_two_tracks_of_one_recording_need_two_replacements(upgrade):
    upgrade.sync("new.flac")
    upgrade.add_row("old.flac")
    upgrade.tag("old.flac", [*OLD_TAGS, OLD_TAGS[1], MANAGED])
    assert upgrade.prune() == 0


@pytest.mark.parametrize("known", ["by its record", "by its titles"])
def test_a_track_that_lidarr_has_no_id_for_counts(upgrade, known):
    upgrade.sync("new.flac")
    upgrade.add_row("old.flac")
    if known == "by its record":
        upgrade.tag("old.flac", [*OLD_TAGS, MANAGED], tracks=2)
    else:
        titles = [("title", "One"), ("title", "Two")]
        upgrade.tag("old.flac", [*OLD_TAGS, *titles, MANAGED], tracks="not known")
    config = replace(upgrade.config, tags=TagMode.REPLACE)
    assert upgrade.prune(config=config) == 0


@pytest.mark.parametrize("what", ["changed since", "a folder"])
def test_a_replacement_that_the_mount_cannot_open_replaces_nothing(upgrade, what):
    new = upgrade.sync("new.flac")
    upgrade.add_row("old.flac")
    upgrade.tag("old.flac", [*OLD_TAGS, MANAGED])
    if what == "changed since":
        new.write_bytes(b"not what was scanned")
    else:
        new.unlink()
        new.mkdir()
    assert upgrade.prune() == 0


def test_a_replacement_whose_tags_were_refused_replaces_nothing(upgrade, capsys):
    upgrade.sync("old.flac")
    upgrade.tracks = [{**upgrade.tracks[0], "title": "x" * (MAX_TAG_VALUE_LEN + 1)}]
    upgrade.sync("new.flac")
    assert upgrade.names() == ["new.flac", "old.flac"]
    assert "invalid record" in capsys.readouterr().err


def test_a_binary_tag_is_no_id(upgrade):
    """It kept the row for good."""
    upgrade.sync("old.flac")
    conn = connect(upgrade.config.db_path)
    try:
        conn.execute(
            "INSERT INTO tags (track_id, key, value, value_blob, ordinal) "
            "SELECT id, 'musicbrainz_trackid', '', x'00', 9 FROM tracks"
        )
        conn.commit()
    finally:
        conn.close()
    upgrade.sync("new.flac")
    assert upgrade.names() == ["new.flac"]


def test_what_another_tool_changed_moves_to_the_upgrade(upgrade, capsys):
    upgrade.sync("old.flac")
    upgrade.edit("old.flac", [("title", "Mine"), ("mood", "calm")], delete=["date"])
    mine = upgrade.tags("old.flac")
    for name in ("new.flac", "newer.flac"):
        upgrade.sync(name)
        assert upgrade.names() == [name]
        assert upgrade.tags(name) == mine
        assert f"{name} has the tags of" in capsys.readouterr().err
    upgrade.sync("newer.flac")
    assert upgrade.tags("newer.flac") == mine
    assert "left the tags of" in capsys.readouterr().err


def test_the_pictures_of_another_tool_move_too(upgrade):
    upgrade.sync("old.flac")
    conn = connect(upgrade.config.db_path)
    try:
        art = upsert_art(conn, b"cover")
        track_id = conn.execute("SELECT id FROM tracks").fetchone()[0]
        replace_track_art(conn, track_id, [(art, 4, "back", "image/png", 3, 2)])
        conn.execute("UPDATE track_art SET depth = 8, colors = 16")
        conn.commit()
    finally:
        conn.close()
    upgrade.sync("new.flac")
    assert upgrade.names() == ["new.flac"]
    conn = connect(upgrade.config.db_path)
    try:
        row = conn.execute(
            "SELECT picture_type, description, mime, width, height, depth, colors FROM track_art"
        )
        assert row.fetchall() == [(4, "back", "image/png", 3, 2, 8, 16)]
    finally:
        conn.close()


def test_pictures_that_another_tool_removed_stay_removed(upgrade):
    def pictures(path, new=None):
        conn = connect(upgrade.config.db_path)
        try:
            track_id = track_id_for_path(conn, str(path))
            if new is not None:
                replace_track_art(conn, track_id, new(conn))
                count = written_value(read_track(conn, track_id).count)
                merge_tags(conn, track_id, [MANAGED, (MANAGED_KEY, count)], ())
                note_written(conn, track_id)
                conn.commit()
            return conn.execute(
                "SELECT count(*) FROM track_art WHERE track_id = ?", (track_id,)
            ).fetchone()[0]
        finally:
            conn.close()

    new = upgrade.sync("new.flac")
    assert pictures(new, lambda conn: [(upsert_art(conn, b"c"), 3, "", "image/png", 1, 1)])
    old = upgrade.add_row("old.flac")
    upgrade.tag(old.name, [*OLD_TAGS, ("musicbrainz_releasetrackid", "track-mbid"), MANAGED])
    upgrade.edit(old.name, [("title", "Mine")])
    assert upgrade.prune() == 1
    assert (upgrade.names(), upgrade.tags(new.name)["title"]) == ([new.name], "Mine")
    assert pictures(new) == 0


def test_changed_tags_do_not_go_to_a_file_with_another_track_besides(upgrade, capsys):
    """One that Lidarr has no id for, which the ids cannot show."""
    upgrade.sync("old.flac")
    upgrade.edit("old.flac", [("title", "Mine")])
    upgrade.tracks.append({"id": 41, "trackFileId": 30, "albumId": 20, "title": "Hidden"})
    upgrade.sync("new.flac")
    assert upgrade.names() == ["new.flac", "old.flac"]
    assert upgrade.tags("old.flac")["title"] == "Mine"
    assert "no one track of Lidarr's to give them to" in capsys.readouterr().err


def test_with_replace_lidarrs_tags_are_written_again(upgrade):
    upgrade.sync("old.flac")
    lidarrs = upgrade.tags("old.flac")
    upgrade.config = replace(upgrade.config, tags=TagMode.REPLACE)
    upgrade.edit("old.flac", [("title", "Mine"), ("mood", "calm")])
    upgrade.sync("old.flac")
    assert upgrade.tags("old.flac") == lidarrs
    upgrade.edit("old.flac", [("title", "Mine"), ("mood", "calm")])
    upgrade.sync("new.flac")
    assert (upgrade.names(), upgrade.tags("new.flac")) == (["new.flac"], lidarrs)


def test_a_changed_row_that_no_one_file_replaces_is_kept(upgrade, capsys):
    """One file for two tracks, and now each has its own."""
    first = upgrade.tracks[0]
    second = {**first, "id": 41, "foreignTrackId": "t2", "foreignRecordingId": "r2"}
    upgrade.tracks = [first, second]
    upgrade.sync("both.flac")
    upgrade.edit("both.flac", [("mood", "calm")])
    upgrade.sync("one.flac")
    two = upgrade.add_row("two.flac")
    upgrade.tracks = [first, {**second, "trackFileId": 31}]
    files = [*upgrade.files(), {"id": 31, "albumId": 20, "artistId": 10, "path": str(two)}]
    upgrade.tag("one.flac", [*OLD_TAGS, ("musicbrainz_releasetrackid", "track-mbid"), MANAGED])
    ids = [("musicbrainz_trackid", "r2"), ("musicbrainz_releasetrackid", "t2")]
    upgrade.tag("two.flac", [OLD_TAGS[0], *ids, MANAGED])
    upgrade.edit("one.flac", [("mood", "calm")])
    capsys.readouterr()

    upgrade.add_row("old.flac")
    pairs = [*OLD_TAGS, ("musicbrainz_releasetrackid", "track-mbid"), *ids, MANAGED]
    upgrade.tag("old.flac", pairs)
    upgrade.edit("old.flac", [("mood", "calm")])
    assert upgrade.prune(track_files=files) == 0
    err = capsys.readouterr().err
    assert "no one track of Lidarr's to give them to" in err
    assert "MUSEFS_LIDARR_TAGS=replace" in err
    replaced = replace(upgrade.config, tags=TagMode.REPLACE)
    assert upgrade.prune(track_files=files, config=replaced) >= 1
    assert "old.flac" not in upgrade.names()


def test_tags_that_the_store_refuses_there_stay_where_they_are(upgrade, monkeypatch, capsys):
    upgrade.sync("old.flac")
    upgrade.edit("old.flac", [("mood", "calm")])

    def refused(conn, old, new_id):
        conn.execute("DELETE FROM tags WHERE track_id = ?", (new_id,))
        raise sqlite3.IntegrityError("too large")

    monkeypatch.setattr("musefs_lidarr.sync.carry_over", refused)
    upgrade.sync("new.flac")
    assert upgrade.names() == ["new.flac", "old.flac"]
    assert upgrade.tags("new.flac")["title"] == "Wildlife Analysis"
    assert "the store does not take them" in capsys.readouterr().err


@pytest.mark.parametrize("layout", [list, as_before_2_0_0], ids=["now", "before 2.0.0"])
def test_a_row_of_an_older_version_is_taken_if_nobody_changed_it(upgrade, layout, capsys):
    upgrade.sync("old.flac")
    now = upgrade.tags("old.flac")
    was = [*layout(lidarr_pairs(upgrade)), MANAGED]
    upgrade.tag("old.flac", was, tracks="not known")
    upgrade.sync("old.flac")
    assert upgrade.tags("old.flac") == now

    # The same for one that an upgrade has left behind.
    upgrade.tag("old.flac", was, tracks="not known")
    upgrade.sync("new.flac")
    assert upgrade.names() == ["new.flac"]
    assert "another tool" not in capsys.readouterr().err


def test_a_row_of_an_older_version_that_may_have_been_changed_is_left(upgrade, capsys):
    upgrade.sync("old.flac")
    was = [*as_before_2_0_0(lidarr_pairs(upgrade)), ("mood", "calm"), MANAGED]
    upgrade.tag("old.flac", was, tracks="not known")
    before = upgrade.tags("old.flac")
    upgrade.sync("old.flac")
    assert upgrade.tags("old.flac") == before
    assert "another tool may have changed them" in capsys.readouterr().err
    upgrade.sync("new.flac")
    assert upgrade.names() == ["new.flac", "old.flac"]
    assert "kept store row for" in capsys.readouterr().err


@pytest.mark.parametrize("scanned", ["the same", "other tags", "nothing"])
def test_a_row_the_plugin_never_wrote_is_compared_with_a_scan(upgrade, scanned, capsys):
    """Picard's sync drops the marker, and a row from before the plugin has none."""
    path = upgrade.add_row("own.flac")
    upgrade.tag("own.flac", [("title", "Mine")])
    scan = upgrade.scan

    def runner(binary, db, targets, **kwargs):
        if db == upgrade.config.db_path:
            return scan(binary, db, targets, **kwargs)
        assert targets == [str(path)]
        if scanned == "nothing":
            raise ScanError("not_found", binary=binary, target=str(path))
        conn = sqlite3.connect(db)
        conn.executescript(SCHEMA_SQL)
        track_id = conn.execute(
            "INSERT INTO tracks (backing_path, format, audio_offset, audio_length, "
            "backing_size, backing_mtime_ns, updated_at) VALUES (?, 'flac', 0, 0, 0, 0, 0)",
            (path_param(str(path)),),
        ).lastrowid
        replace_tags(conn, track_id, [("title", "Mine" if scanned == "the same" else "Else")])
        conn.commit()
        conn.close()

    upgrade.scan = runner
    upgrade.sync("own.flac")
    err = capsys.readouterr().err
    if scanned == "the same":
        assert upgrade.tags("own.flac")["title"] == "Wildlife Analysis"
        assert "left the tags" not in err
    else:
        assert upgrade.tags("own.flac") == {"title": "Mine"}
        why = "has changed" if scanned == "other tags" else "may have changed"
        assert f"another tool {why} them" in err


@pytest.fixture
def rename(upgrade):
    """The one track, in hardlink mode, with a row for its old name and one for the new, as
    when the scan did not see that they are one file."""

    class Rename:
        def __init__(self):
            upgrade.config = replace(upgrade.config, link_mode=LinkMode.HARDLINK)
            self.old = upgrade.sync("old.flac")
            self.new = upgrade.sync("new.flac")
            assert upgrade.names() == ["new.flac"]
            self.old = upgrade.add_row("old.flac")
            upgrade.tag("old.flac", [*lidarr_pairs(upgrade), MANAGED])
            self.old.unlink()
            self.said = []

        def prune(self, *, previous=None, config=None):
            files = [{**upgrade.files()[0], "path": str(self.new)}]
            return sync_rename_prune(
                config=config or upgrade.config,
                event=LidarrEvent(
                    event_type=EventType.RENAME,
                    raw_type="Rename",
                    paths=[str(self.new)],
                    previous_paths=[str(self.old)] if previous is None else previous,
                ),
                stats=LidarrStats(),
                track_files=files,
                tracks=upgrade.tracks,
                albums_by_id=upgrade.albums,
                artists_by_id=upgrade.artists,
                art_by_album_id=upgrade.art,
                scanner=upgrade.scan,
                warning_printer=lambda message, **_: self.said.append(message),
            )

    return Rename()


def test_a_rename_removes_the_row_of_the_old_path(rename, upgrade):
    assert rename.prune() == 1
    assert upgrade.names() == ["new.flac"]
    assert rename.said == []


def test_a_rename_takes_the_tags_of_another_tool_along(rename, upgrade):
    upgrade.edit("old.flac", [("title", "Mine")])
    assert rename.prune() == 1
    assert upgrade.names() == ["new.flac"]
    assert upgrade.tags("new.flac")["title"] == "Mine"


@pytest.mark.parametrize(
    "why", ["not ours", "no new row", "new row is stale", "old file there", "symlinks", "uneven"]
)
def test_a_rename_keeps_the_row_of_the_old_path(rename, upgrade, why):
    kwargs = {}
    if why == "not ours":  # it was deleted, and another tool's tags with it (#845)
        upgrade.tag("old.flac", [("title", "Mine")])
    elif why == "no new row":
        conn = connect(upgrade.config.db_path)
        conn.execute("DELETE FROM tracks WHERE backing_path = ?", (path_param(str(rename.new)),))
        conn.commit()
        conn.close()
    elif why == "new row is stale":
        rename.new.write_bytes(b"not what was scanned")
    elif why == "old file there":
        rename.old.touch()
    elif why == "symlinks":
        kwargs["config"] = replace(upgrade.config, link_mode=LinkMode.SYMLINK)
    else:
        kwargs["previous"] = [str(rename.old), "/another"]
    assert rename.prune(**kwargs) == 0
    assert "old.flac" in upgrade.names()
    assert len(rename.said) == (why == "uneven")


def test_a_rename_keeps_a_row_whose_path_it_cannot_stat(rename, upgrade, monkeypatch):
    """A stat failure on the old path is not a rename: the row survives and the
    operator is told why nothing was pruned (#692)."""
    real_lstat = os.lstat

    def fake_lstat(path, *args, **kwargs):
        if path == str(rename.old):
            raise PermissionError(13, "Permission denied")
        return real_lstat(path, *args, **kwargs)

    monkeypatch.setattr(os, "lstat", fake_lstat)
    assert rename.prune() == 0
    assert "old.flac" in upgrade.names()
    assert len(rename.said) == 1
    assert "cannot stat" in rename.said[0]


def test_a_rename_keeps_a_row_with_a_dead_link_at_its_path(rename, upgrade):
    """It can lead to a drive that is not there."""
    rename.old.symlink_to("/nowhere/at/all")
    assert rename.prune() == 0
    assert "old.flac" in upgrade.names()


def test_a_rename_leaves_a_store_of_another_schema_alone(rename, upgrade):
    conn = connect(upgrade.config.db_path)
    conn.execute("PRAGMA user_version = 99999")
    conn.commit()
    conn.close()
    with pytest.raises(SchemaMismatch):
        rename.prune()


def test_a_delete_spares_what_lidarr_has_again(upgrade):
    """Added again while the delete's sync waited for its turn."""
    upgrade.sync("new.flac")
    upgrade.add_row("old.flac")
    upgrade.tag("old.flac", [*OLD_TAGS, MANAGED])
    event = LidarrEvent(
        event_type=EventType.ALBUM_DELETED,
        raw_type="AlbumDeleted",
        album_mbid="release-group-mbid",
    )
    assert prune_deleted(config=upgrade.config, event=event, files_now=upgrade.files()) == 1
    assert upgrade.names() == ["new.flac"]


def test_the_tag_setting_has_two_values():
    env = {"MUSEFS_DB": "/s.db"}
    assert config_from_env(env).tags is TagMode.KEEP
    assert config_from_env({**env, "MUSEFS_LIDARR_TAGS": " Replace "}).tags is TagMode.REPLACE
    with pytest.raises(ConfigError, match="must be 'keep' or 'replace', got 'merge'"):
        config_from_env({**env, "MUSEFS_LIDARR_TAGS": "merge"})


OF_THE_TRACK = ("musicbrainz_releasetrackid", "track-mbid")
OF_ANOTHER = ("musicbrainz_releasetrackid", "other-track-mbid")
REPLACE = {"tags": TagMode.REPLACE}


@pytest.mark.parametrize("what", ["title", "picture"])
def test_a_change_right_after_the_scan_is_kept(upgrade, what, capsys):
    """The row is new, and all the same another tool can have got to it first."""
    scan = upgrade.scan

    def then_changed(binary, db, targets, *, revalidate=False, **kwargs):
        scan(binary, db, targets, revalidate=revalidate, **kwargs)
        if db == upgrade.config.db_path and revalidate:
            if what == "title":
                upgrade.edit("new.flac", [("title", "Mine")])
            else:
                upgrade.cover("new.flac", b"mine")

    upgrade.scan = then_changed
    upgrade.art = {20: ArtImage(data=b"lidarr", mime="image/png")}
    upgrade.sync("new.flac")
    if what == "title":
        assert upgrade.tags("new.flac") == {"title": "Mine"}
    else:
        assert upgrade.cover("new.flac") == [b"mine"]
    assert "another tool has changed them" in capsys.readouterr().err


@pytest.fixture
def twins(upgrade, tmp_path):
    """Two tracks of one recording. The row of the first is left behind by an upgrade, with
    another tool's title, and the second has its file, ``two.flac``."""
    first = upgrade.tracks[0]
    second = {**first, "id": 41, "trackFileId": 31, "foreignTrackId": "other-track-mbid"}
    upgrade.tracks = [first, second]
    upgrade.add_row("two.flac")
    upgrade.tag("two.flac", [*OLD_TAGS, OF_ANOTHER, ("title", "Second"), MANAGED])
    upgrade.add_row("old.flac")
    upgrade.new = tmp_path / "new.flac"
    upgrade.new.write_bytes(b"new")
    upgrade.link.symlink_to(upgrade.new)
    two = {"id": 31, "albumId": 20, "artistId": 10, "path": str(tmp_path / "two.flac")}
    upgrade.both = [*upgrade.files(), two]
    return upgrade


@pytest.mark.parametrize("release", ["the same release", "another release"])
@pytest.mark.parametrize("new", ["damaged", "not there"])
@pytest.mark.parametrize("mode", [{}, REPLACE], ids=["keep", "replace"])
def test_a_track_is_not_taken_for_another_of_the_same_recording(twins, release, new, mode):
    """The second went for the replacement of the first."""
    of = OF_THE_TRACK if release == "the same release" else (OF_THE_TRACK[0], "before")
    twins.tag("old.flac", [*OLD_TAGS, of, ("title", "First"), MANAGED])
    twins.edit("old.flac", [("title", "Mine")])
    files = twins.both
    if new == "not there":
        files = files[1:]
        twins.tracks[0] = {**twins.tracks[0], "trackFileId": 0}
    config = replace(twins.config, **mode)
    assert twins.prune(config=config, track_files=files) == 0
    assert twins.tags("two.flac")["title"] == "Second"
    assert twins.tags("old.flac")["title"] == "Mine"


def test_tags_go_to_the_right_one_of_two_tracks_of_a_recording(twins):
    twins.tag("old.flac", [*OLD_TAGS, OF_THE_TRACK, ("title", "First"), MANAGED])
    twins.edit("old.flac", [("title", "Mine")])
    twins.add_row("new.flac")
    twins.tag("new.flac", [*OLD_TAGS, OF_THE_TRACK, ("title", "First"), MANAGED])
    assert twins.prune(track_files=twins.both) == 1
    assert twins.tags("new.flac")["title"] == "Mine"
    assert twins.tags("two.flac")["title"] == "Second"


@pytest.mark.parametrize("known", ["each its own", "neither"])
def test_two_tracks_of_a_recording_do_not_go_to_one(upgrade, known):
    """Lidarr has another release now, on which the recording is only once. Nothing tells
    which of the two it is, also if the rows do not have the track on its release."""
    upgrade.sync("new.flac")
    for name in ("one.flac", "two.flac"):
        upgrade.add_row(name)
        of = [("musicbrainz_releasetrackid", name)] if known == "each its own" else []
        upgrade.tag(name, [*OLD_TAGS, *of, MANAGED])
        upgrade.edit(name, [("title", name)])
    assert upgrade.prune() == 0
    assert upgrade.tags("new.flac")["title"] == "Wildlife Analysis"
    assert upgrade.prune(config=replace(upgrade.config, **REPLACE)) == 2


def test_an_older_copy_of_the_very_same_track_is_no_other_track(upgrade):
    upgrade.sync("new.flac")
    for name in ("older.flac", "old.flac"):
        upgrade.add_row(name)
        of = ("musicbrainz_releasetrackid", "on-the-release-before")
        upgrade.tag(name, [*OLD_TAGS, of, MANAGED])
    upgrade.edit("old.flac", [("title", "Mine")])
    assert upgrade.prune() == 2
    assert upgrade.tags("new.flac")["title"] == "Mine"


@pytest.mark.parametrize("row", ["written", "changed", "with replace"])
@pytest.mark.parametrize("recording", ["another", "the same"])
def test_a_rename_leaves_a_path_that_has_another_track_by_now(rename, upgrade, row, recording):
    """Its sync waited, and the path was used again meanwhile."""
    first = upgrade.tracks[0]
    of = {"foreignTrackId": "other-track-mbid", "title": "Another"}
    if recording == "another":
        of["foreignRecordingId"] = "other-recording-mbid"
    else:
        upgrade.tracks = [{**first, "trackFileId": 0}]
    upgrade.tracks = [*(upgrade.tracks if recording == "the same" else []), {**first, **of}]
    upgrade.tag("new.flac", [*lidarr_pairs(upgrade), MANAGED])
    if row != "written":
        upgrade.edit("old.flac", [("title", "Mine")])
    before = upgrade.tags("old.flac")
    config = replace(upgrade.config, **(REPLACE if row == "with replace" else {}))
    assert rename.prune(config=config) == 0
    assert upgrade.tags("new.flac")["title"] == "Another"
    assert upgrade.tags("old.flac") == before
    assert "nothing shows that" in rename.said[0]


@pytest.fixture
def two_albums(upgrade, sample_album):
    """The second album has a track of its own on ``shared.flac``."""
    upgrade.albums[21] = {**sample_album, "id": 21, "foreignAlbumId": "second-group"}
    second = {**upgrade.tracks[0], "id": 41, "albumId": 21, "trackFileId": 31}
    upgrade.tracks = [{**upgrade.tracks[0], "albumId": 20}, second]
    shared = upgrade.add_row("shared.flac")
    upgrade.second = {"id": 31, "albumId": 21, "artistId": 10, "path": str(shared)}
    return upgrade


def test_a_file_that_two_albums_share_replaces_nothing(two_albums, capsys):
    """Neither is written, and the row that one has from before is not the proof."""
    upgrade = two_albums
    upgrade.add_row("old.flac")
    pairs = [*OLD_TAGS, OF_THE_TRACK, MANAGED]
    upgrade.tag("old.flac", pairs)
    upgrade.tag("shared.flac", pairs)
    first = {**upgrade.second, "id": 30, "albumId": 20}
    upgrade.sync_files([first, upgrade.second])
    assert upgrade.names() == ["old.flac", "shared.flac"]
    assert "multiple Lidarr track files match" in capsys.readouterr().err


def test_a_file_that_another_album_has_now_keeps_its_row(two_albums):
    """It is still as the first album had it, since another tool has changed it."""
    upgrade = two_albums
    upgrade.sync("new.flac")
    upgrade.tag("shared.flac", [*OLD_TAGS, OF_THE_TRACK, MANAGED])
    upgrade.edit("shared.flac", [("title", "Mine")])
    upgrade.sync_files([*upgrade.files(), upgrade.second])
    assert upgrade.names() == ["new.flac", "shared.flac"]
    assert upgrade.tags("shared.flac")["title"] == "Mine"


@pytest.mark.parametrize("kept", [False, True])
def test_a_file_whose_row_is_of_another_album_replaces_nothing(upgrade, kept):
    """With the very same tracks, which is all that was compared."""
    new = upgrade.sync("new.flac")
    upgrade.add_row("old.flac")
    upgrade.tag("old.flac", [*OLD_TAGS, OF_THE_TRACK, MANAGED])
    pairs = [("musicbrainz_releasegroupid", "another"), OLD_TAGS[1], OF_THE_TRACK, MANAGED]
    upgrade.tag("new.flac", pairs)
    stats = LidarrStats(kept=[(str(new), "it is")] if kept else [])
    assert upgrade.prune(stats=stats) == 0


OF_LIDARR = ArtImage(data=b"lidarr", mime="image/png")


@pytest.mark.parametrize("row", ["no marker", "before 2.0.0"])
@pytest.mark.parametrize("cover", ["another tool's", "Lidarr's", "the file's"])
def test_a_picture_shows_that_a_row_was_changed(upgrade, row, cover, capsys):
    """Its tags are Lidarr's, and that was enough to replace a cover picked by hand."""
    path = upgrade.add_row("own.flac")
    pairs = lidarr_pairs_of(upgrade, path)
    upgrade.tag("own.flac", [*pairs, MANAGED] if row == "before 2.0.0" else pairs, "not known")
    upgrade.art = {20: OF_LIDARR}
    if cover != "the file's":
        upgrade.cover("own.flac", {"Lidarr's": b"lidarr"}.get(cover, b"mine"))
    upgrade.sync("own.flac")
    changed = cover == "another tool's"
    assert upgrade.cover("own.flac") == [b"mine" if changed else b"lidarr"]
    assert ("left the tags of" in capsys.readouterr().err) == changed


PNG = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x03\0\0\0\x02\x08\x03\0\0\0\0\0\0\0"


def describe(upgrade, **fields):
    """What is said of every picture, after ``fields`` were set, as another tool may."""
    conn = connect(upgrade.config.db_path)
    try:
        for name, value in fields.items():
            conn.execute(f"UPDATE track_art SET {name} = ?", (value,))
        conn.commit()
        return conn.execute(
            "SELECT mime, width, height, depth, colors FROM track_art ORDER BY track_id"
        ).fetchall()
    finally:
        conn.close()


DESCRIPTION = {"mime": "image/x-mine", "width": 9, "height": 9, "depth": 9, "colors": 9}


@pytest.mark.parametrize("row", ["now", "before 2.0.0"])
@pytest.mark.parametrize("field", DESCRIPTION)
def test_what_another_tool_says_of_a_picture_is_kept(upgrade, row, field, capsys):
    upgrade.art = {20: ArtImage(data=PNG, mime="image/png")}
    path = upgrade.sync("own.flac")
    assert describe(upgrade) == [("image/png", 3, 2, 0, 0)]
    if row == "before 2.0.0":
        upgrade.tag("own.flac", [*lidarr_pairs_of(upgrade, path), MANAGED], "not known")
    mine = describe(upgrade, **{field: DESCRIPTION[field]})
    upgrade.sync("own.flac")
    assert describe(upgrade) == mine
    assert "left the tags of" in capsys.readouterr().err
    # It goes along to the file of an upgrade as well, or the old row stays.
    upgrade.sync("new.flac")
    assert mine[0] in describe(upgrade)


@pytest.mark.parametrize("width, height", [(3, 2), (None, None)])
def test_a_cover_from_before_2_0_0_has_no_dimensions_or_the_right_ones(upgrade, width, height):
    upgrade.art = {20: ArtImage(data=PNG, mime="image/png")}
    path = upgrade.sync("own.flac")
    upgrade.tag("own.flac", [*lidarr_pairs_of(upgrade, path), MANAGED], "not known")
    describe(upgrade, width=width, height=height)
    upgrade.sync("own.flac")
    assert describe(upgrade) == [("image/png", 3, 2, 0, 0)]


@pytest.fixture
def in_the_file(upgrade):
    """Every file has the very picture that Lidarr has, and says more of it. ``musefs`` puts
    that back in the store whenever it reads the file again."""
    upgrade.art = {20: ArtImage(data=PNG, mime="image/png")}
    scan = upgrade.scan

    def with_the_picture(binary, db, targets, **kwargs):
        result = scan(binary, db, targets, **kwargs)
        conn = connect(db)
        art = upsert_art(conn, PNG)
        new = "SELECT id FROM tracks WHERE id NOT IN (SELECT track_id FROM track_art)"
        for (track_id,) in conn.execute(new).fetchall():
            replace_track_art(conn, track_id, [(art, 3, "", "image/PNG", 3, 2)])
            conn.execute("UPDATE track_art SET depth = 24 WHERE track_id = ?", (track_id,))
        conn.commit()
        conn.close()
        return result

    upgrade.scan = with_the_picture
    return {"mime": "image/PNG", "width": 3, "height": 2, "depth": 24}


@pytest.mark.parametrize("then", ["old.flac", "new.flac"])
def test_what_a_revalidate_says_of_a_picture_is_no_change_of_another_tool(
    upgrade, in_the_file, then, capsys
):
    upgrade.sync("old.flac")
    describe(upgrade, **in_the_file)
    upgrade.sync(then)
    assert upgrade.names() == [then]
    assert describe(upgrade) == [("image/png", 3, 2, 0, 0)]
    err = capsys.readouterr().err
    assert "left the tags of" not in err and "has the tags of" not in err


@pytest.mark.parametrize("depth", [24, 9])
def test_a_rename_tells_that_from_a_change_too(rename, upgrade, in_the_file, depth):
    upgrade.cover("old.flac", PNG)
    upgrade.tag("old.flac", [*lidarr_pairs(upgrade), MANAGED])
    describe(upgrade, **{**in_the_file, "depth": depth})
    assert rename.prune() == 1
    assert any("has the tags of" in said for said in rename.said) == (depth == 9)


@pytest.mark.parametrize("cover", [b"mine", b"lidarr"])
def test_an_old_row_with_a_picture_of_its_own_is_kept(upgrade, cover):
    upgrade.sync("new.flac")
    upgrade.add_row("old.flac")
    upgrade.tag("old.flac", [*lidarr_pairs(upgrade), MANAGED], "not known")
    upgrade.cover("old.flac", cover)
    assert upgrade.prune(art_by_album_id={20: OF_LIDARR}) == (cover == b"lidarr")


@pytest.mark.parametrize("cover", [b"mine", b"lidarr"])
def test_a_rename_keeps_an_old_row_with_a_picture_of_its_own(rename, upgrade, cover):
    upgrade.tag("old.flac", [*lidarr_pairs(upgrade), MANAGED], "not known")
    upgrade.cover("old.flac", cover)
    upgrade.art = {20: OF_LIDARR}
    assert rename.prune() == (cover == b"lidarr")


@pytest.mark.parametrize("when", ["before", "during"])
def test_a_missing_file_does_not_keep_the_others_from_being_compared(tmp_path, upgrade, when):
    """``musefs`` stops at it, and the others went for changed."""
    good, gone = tmp_path / "good.flac", tmp_path / "gone.flac"
    good.touch()
    if when == "during":
        gone.touch()

    def runner(binary, db, targets, **kwargs):
        gone.unlink(missing_ok=True)
        if str(gone) in targets:
            raise ScanError("failed", binary=binary, target=str(gone))
        upgrade.scan(binary, db, targets, **kwargs)

    assert list(as_scanned("musefs", [str(gone), str(good)], runner=runner)) == [str(good)]


@pytest.mark.parametrize(
    ("live", "stored", "fits"),
    [
        (5, 5, True),
        (5, 6, False),
        (5, 0, True),  # none recorded
        (0, 6, False),
        ((1 << 64) - 2, -2, True),
        (1 << 63, -(1 << 63), True),
    ],
)
def test_a_row_of_another_inode_is_not_of_the_file(upgrade, monkeypatch, live, stored, fits):
    """The mount refuses it, whatever its size and times."""
    path = upgrade.sync("new.flac")
    upgrade.add_row("old.flac")
    upgrade.tag("old.flac", [*OLD_TAGS, MANAGED])
    upgrade.set("new.flac", "backing_ino", stored)
    real_stat = os.stat

    def stat_of(target, *args, **kwargs):
        found = real_stat(target, *args, **kwargs)
        if os.fspath(target) not in (str(path), os.fsencode(path)):
            return found
        fields = ("st_mode", "st_size", "st_mtime_ns", "st_ctime_ns")
        return SimpleNamespace(st_ino=live, **{name: getattr(found, name) for name in fields})

    monkeypatch.setattr("musefs_lidarr.ownership.os.stat", stat_of)
    assert upgrade.prune() == fits
