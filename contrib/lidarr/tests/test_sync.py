import io
import os
import sqlite3
import sys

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
from musefs_common.store import replace_tags, tags_for_track, track_ids_by_tag

from musefs_lidarr.errors import LidarrApiError
from musefs_lidarr.events import EventType, LidarrEvent
from musefs_lidarr.import_link import LinkMode
from musefs_lidarr.mapping import MANAGED_KEY, MANAGED_VALUE
from musefs_lidarr.sync import (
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
    assert f"not scanned, not there: '{gone}'" in capsys.readouterr().err
    scan_if_enabled(config=config, paths=[gone], runner=runner)
    assert len(scanned) == 2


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
    config = SyncConfig(db_path=db_path, link_mode=LinkMode.SYMLINK, autoscan=False)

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
    finally:
        conn.close()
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
        MANAGED_KEY: [MANAGED_VALUE],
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
    config = SyncConfig(db_path=db_path, link_mode=LinkMode.SYMLINK, autoscan=False)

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
    config = SyncConfig(db_path=db_path, link_mode=LinkMode.SYMLINK, autoscan=False)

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
    config = SyncConfig(db_path=db_path, link_mode=LinkMode.SYMLINK, autoscan=False)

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


def test_symlink_rename_does_not_prune_previous_placeholder(
    db_path, make_track, sample_track_file, tmp_path
):
    key = realpath_key(sample_track_file["path"])
    tid = make_track(key)
    old_placeholder = tmp_path / "old.flac"
    config = SyncConfig(db_path=db_path, link_mode=LinkMode.SYMLINK, autoscan=False)

    pruned = sync_rename_prune(config=config, previous_paths=[str(old_placeholder)])

    assert pruned == 0
    conn = connect(db_path)
    try:
        assert track_id_for_path(conn, key) == tid
    finally:
        conn.close()


def test_hardlink_rename_prunes_previous_missing_path(db_path, make_track, tmp_path):
    old_path = tmp_path / "old.flac"
    make_track(realpath_key(old_path))
    config = SyncConfig(db_path=db_path, link_mode=LinkMode.HARDLINK, autoscan=False)

    pruned = sync_rename_prune(config=config, previous_paths=[str(old_path)])

    assert pruned == 1
    conn = connect(db_path)
    try:
        assert track_id_for_path(conn, realpath_key(old_path)) is None
    finally:
        conn.close()


def test_hardlink_rename_keeps_a_previous_path_it_cannot_stat(
    db_path, make_track, tmp_path, monkeypatch
):
    """A stat failure on the old path is not a rename: the row survives and the
    operator is told why nothing was pruned (#692)."""
    old_path = tmp_path / "old.flac"
    key = realpath_key(old_path)
    make_track(key)
    real_stat = os.stat

    def fake_stat(path, *args, **kwargs):
        if str(path) == key:
            raise PermissionError(13, "Permission denied")
        return real_stat(path, *args, **kwargs)

    monkeypatch.setattr(os, "stat", fake_stat)
    config = SyncConfig(db_path=db_path, link_mode=LinkMode.HARDLINK, autoscan=False)
    warnings = []

    pruned = sync_rename_prune(
        config=config,
        previous_paths=[str(old_path)],
        warning_printer=lambda message, **kwargs: warnings.append(message),
    )

    assert pruned == 0
    conn = connect(db_path)
    try:
        assert conn.execute("SELECT COUNT(*) FROM tracks").fetchone()[0] == 1
    finally:
        conn.close()
    assert len(warnings) == 1
    assert key in warnings[0]
    assert "cannot stat" in warnings[0]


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
    )
    calls = []

    def fake_scan(binary, db_path_arg, targets, *, revalidate, timeout=None):
        calls.append(("revalidate" if revalidate else "scan", binary, db_path_arg, targets))

    def fake_prune(*, config, previous_paths):
        calls.append(("prune", config, previous_paths))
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
    config = SyncConfig(db_path=db_path, link_mode=LinkMode.SYMLINK, autoscan=False)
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
    assert "album 20" in capsys.readouterr().err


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
    pruned = prune_deleted(config=config, event=event)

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
    assert prune_deleted(config=config, event=event) == 2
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

    assert prune_deleted(config=config, event=event) == 1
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
        prune_deleted(config=config, event=event)

    conn = connect(db_path)
    try:
        assert conn.execute("SELECT COUNT(*) FROM tracks").fetchone()[0] == 1
    finally:
        conn.close()


def test_sync_rename_prune_refuses_on_schema_mismatch(db_path, make_track, tmp_path):
    import pytest
    from musefs_common import connect
    from musefs_common.errors import SchemaMismatch

    from musefs_lidarr.import_link import LinkMode
    from musefs_lidarr.sync import SyncConfig, sync_rename_prune

    old_path = tmp_path / "old.flac"  # never created == missing == would prune
    make_track(str(old_path))
    conn = connect(db_path)
    try:
        conn.execute("PRAGMA user_version = 99999")
        conn.commit()
    finally:
        conn.close()

    config = SyncConfig(db_path=db_path, link_mode=LinkMode.HARDLINK)
    with pytest.raises(SchemaMismatch):
        sync_rename_prune(config=config, previous_paths=[str(old_path)])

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
        config = SyncConfig(db_path=db_path, link_mode=LinkMode.SYMLINK, autoscan=False)

        def __init__(self):
            self.link = link
            self.tracks = [track]
            self.albums = {20: sample_album}

        def add_row(self, name):
            path = tmp_path / name
            path.write_bytes(os.fsencode(name))
            conn = connect(db_path)
            try:
                conn.execute(
                    "INSERT INTO tracks (backing_path, format, audio_offset, audio_length, "
                    "backing_size, backing_mtime_ns, updated_at) VALUES (?, 'flac', 0, 0, 0, 0, 0)",
                    (path_param(str(path)),),
                )
                conn.commit()
            finally:
                conn.close()
            return path

        def files(self):
            return [{"id": 30, "albumId": 20, "artistId": 10, "path": str(link)}]

        def sync(self, name):
            rows_before = managed_rows(self.config)
            path = self.add_row(name)
            link.unlink(missing_ok=True)
            link.symlink_to(path)
            files = self.files()
            sync_event_with_payloads(
                config=self.config,
                rows_before=rows_before,
                event=LidarrEvent(
                    event_type=EventType.ALBUM_DOWNLOAD,
                    raw_type="AlbumDownload",
                    paths=[f["path"] for f in files],
                ),
                track_files=files,
                tracks=self.tracks,
                albums_by_id=self.albums,
                artists_by_id={10: sample_artist},
            )
            return path

        def tag(self, name, pairs):
            conn = connect(db_path)
            try:
                track_id = track_id_for_path(conn, str(tmp_path / name))
                replace_tags(conn, track_id, pairs)
                conn.commit()
            finally:
                conn.close()

        def prune(self, **kw):
            args = {
                "config": self.config,
                "rows_before": managed_rows(self.config),
                "track_files": self.files(),
                "tracks": self.tracks,
                "albums_by_id": self.albums,
            }
            return prune_superseded(**{**args, **kw})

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
    upgrade.tag("new.flac", [*OLD_TAGS, MANAGED])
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

    read = {"upgrade": tags_for_track, "album delete": track_ids_by_tag}[delete]

    def read_then_retag(conn, *args):
        found = read(conn, *args)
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
        assert prune_deleted(config=upgrade.config, event=event) == 2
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
