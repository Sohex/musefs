import pytest
from musefs_common import ArtImage, realpath_key
from musefs_common.contract import normalize_rows

from musefs_lidarr import mapping
from musefs_lidarr.mapping import (
    SkippedPath,
    Use,
    _album_cover_url,
    build_pairs,
    records_for_paths,
    track_files_by_key,
    written_value,
)


def test_build_pairs_maps_core_tags(sample_artist, sample_album, sample_track):
    pairs = build_pairs(track=sample_track, album=sample_album, artist=sample_artist)

    # Set semantics per key (the store's), but the whole set: an extra key or a
    # repeated value fails, which membership checks let through.
    assert normalize_rows(pairs) == {
        "title": ["Wildlife Analysis"],
        "artist": ["Boards of Canada"],
        "albumartist": ["Boards of Canada"],
        "album": ["Music Has the Right to Children"],
        "tracknumber": ["1"],
        "discnumber": ["1"],
        "date": ["1998-04-20"],
        "musicbrainz_artistid": ["artist-mbid"],
        "musicbrainz_albumid": ["release-mbid"],
        "musicbrainz_releasegroupid": ["release-group-mbid"],
        "musicbrainz_trackid": ["recording-mbid"],
        "musicbrainz_releasetrackid": ["track-mbid"],
        "genre": ["Electronic", "IDM"],
    }


def test_track_files_by_the_path_the_store_has(sample_track_file, tmp_path):
    link = tmp_path / "link.flac"
    link.symlink_to(sample_track_file["path"])
    other = {"id": 31, "path": str(link)}
    key = realpath_key(sample_track_file["path"])
    assert track_files_by_key([sample_track_file, other]) == {key: [sample_track_file, other]}


def test_a_path_of_two_track_files_is_skipped_and_the_rest_are_not(
    sample_track_file, sample_track, sample_album, sample_artist, tmp_path
):
    double = [dict(sample_track_file, id=n, path=str(tmp_path / "double.flac")) for n in (31, 32)]
    records, skipped = records_for_paths(
        paths=[double[0]["path"], sample_track_file["path"]],
        track_files=[sample_track_file, *double],
        tracks=[sample_track],
        albums_by_id={20: sample_album},
        artists_by_id={10: sample_artist},
    )
    assert [record.key for record in records] == [realpath_key(sample_track_file["path"])]
    assert [(s.path, s.reason) for s in skipped] == [
        (double[0]["path"], "multiple Lidarr track files match: 31, 32")
    ]


def test_each_path_is_resolved_once(
    monkeypatch, sample_track_file, sample_track, sample_album, sample_artist
):
    """With 1,000 files it was a million times, 22 s on a local disk (#868)."""
    files = [dict(sample_track_file, id=n, path=f"/m/{n}.flac") for n in range(1000)]
    resolved = []
    monkeypatch.setattr(mapping, "realpath_key", lambda path: resolved.append(path) or path)
    records, _ = records_for_paths(
        paths=[file["path"] for file in files],
        track_files=files,
        tracks=[dict(sample_track, trackFileId=n) for n in range(1000)],
        albums_by_id={20: sample_album},
        artists_by_id={10: sample_artist},
    )
    assert len(records) == 1000
    assert len(resolved) == 2000  # once for each path, and once for each track file


def test_records_for_paths_builds_record(
    sample_artist, sample_album, sample_track, sample_track_file
):
    records, skipped = records_for_paths(
        paths=[sample_track_file["path"]],
        track_files=[sample_track_file],
        tracks=[sample_track],
        albums_by_id={20: sample_album},
        artists_by_id={10: sample_artist},
    )

    assert skipped == []
    assert len(records) == 1
    assert records[0].key == realpath_key(sample_track_file["path"])
    assert ("title", "Wildlife Analysis") in records[0].pairs


def test_records_for_paths_uses_each_track_files_own_album(
    sample_artist, sample_album, sample_track_file, tmp_path
):
    second_path = tmp_path / "library" / "02 - Second.flac"
    second_path.write_bytes(b"audio")
    second_album = dict(sample_album, id=21, title="Geogaddi")
    first_track = {
        "id": 40,
        "artistId": 10,
        "albumId": 20,
        "trackFileId": sample_track_file["id"],
        "trackNumber": "1",
        "mediumNumber": 1,
        "title": "Wildlife Analysis",
    }
    second_track_file = dict(sample_track_file, id=31, albumId=21, path=str(second_path))
    second_track = dict(first_track, id=41, albumId=21, trackFileId=31, title="Ready Lets Go")

    records, skipped = records_for_paths(
        paths=[sample_track_file["path"], str(second_path)],
        track_files=[sample_track_file, second_track_file],
        tracks=[first_track, second_track],
        albums_by_id={20: sample_album, 21: second_album},
        artists_by_id={10: sample_artist},
    )

    assert skipped == []
    by_key = {record.key: record for record in records}
    assert ("album", "Music Has the Right to Children") in by_key[
        realpath_key(sample_track_file["path"])
    ].pairs
    assert ("album", "Geogaddi") in by_key[realpath_key(second_path)].pairs


def test_records_for_paths_emits_multitrack_pairs_in_lidarr_order(
    sample_artist, sample_album, sample_track, sample_track_file
):
    second_track = dict(
        sample_track,
        id=41,
        title="Second linked track",
        trackNumber="2",
    )

    records, skipped = records_for_paths(
        paths=[sample_track_file["path"]],
        track_files=[sample_track_file],
        tracks=[sample_track, second_track],
        albums_by_id={20: sample_album},
        artists_by_id={10: sample_artist},
    )

    assert skipped == []
    titles = [value for key, value in records[0].pairs if key == "title"]
    assert titles == ["Wildlife Analysis", "Second linked track"]


def test_records_for_paths_emits_album_artist_pairs_once_per_file(
    sample_artist, sample_album, sample_track, sample_track_file
):
    # A single-file release linking N tracks (cue-style) must not duplicate the
    # album/artist-level tags N times (#539); only track-level fields repeat.
    second_track = dict(sample_track, id=41, title="Second linked track", trackNumber="2")

    records, skipped = records_for_paths(
        paths=[sample_track_file["path"]],
        track_files=[sample_track_file],
        tracks=[sample_track, second_track],
        albums_by_id={20: sample_album},
        artists_by_id={10: sample_artist},
    )

    assert skipped == []
    pairs = records[0].pairs
    keys = [key for key, _ in pairs]
    for once_key in (
        "artist",
        "albumartist",
        "album",
        "date",
        "musicbrainz_artistid",
        "musicbrainz_albumid",
    ):
        assert keys.count(once_key) == 1, f"{once_key} duplicated: {pairs!r}"
    # Genres (album + artist, deduped) also appear once apiece, not per track.
    assert keys.count("genre") == 2
    # Track-level fields still repeat per linked track.
    assert keys.count("title") == 2
    assert [v for k, v in pairs if k == "tracknumber"] == ["1", "2"]


def test_records_for_paths_marks_records_as_lidarr_managed(
    sample_artist, sample_album, sample_track, sample_track_file
):
    # Lidarr stamps an ownership marker so prune_deleted never touches rows it
    # did not write (scanner-seeded MBIDs look identical otherwise) (#546).
    from musefs_lidarr.mapping import MANAGED_KEY, MANAGED_VALUE

    records, _ = records_for_paths(
        paths=[sample_track_file["path"]],
        track_files=[sample_track_file],
        tracks=[sample_track],
        albums_by_id={20: sample_album},
        artists_by_id={10: sample_artist},
    )

    pairs = records[0].pairs
    # And how many tracks the file has, with room for the digest of what is written.
    marks = [value for key, value in pairs if key == MANAGED_KEY]
    assert marks == [MANAGED_VALUE, " ".join(["1", "0" * 64, "0" * 64])]


def test_records_for_paths_returns_reason_for_missing_linked_tracks(
    sample_artist, sample_album, sample_track_file
):
    records, skipped = records_for_paths(
        paths=[sample_track_file["path"]],
        track_files=[sample_track_file],
        tracks=[],
        albums_by_id={20: sample_album},
        artists_by_id={10: sample_artist},
    )

    assert records == []
    assert skipped == [
        SkippedPath(
            path=sample_track_file["path"],
            reason="multi-track metadata unavailable",
        )
    ]


def test_album_cover_url_prefers_cover_type():
    album = {
        "images": [
            {"coverType": "fanart", "url": "/MediaCover/Albums/20/fanart.jpg"},
            {"coverType": "cover", "url": "/MediaCover/Albums/20/cover.jpg"},
        ]
    }

    assert _album_cover_url(album) == "/MediaCover/Albums/20/cover.jpg"


def test_album_cover_url_falls_back_to_first_image():
    album = {"images": [{"coverType": "poster", "remoteUrl": "http://img/poster.jpg"}]}

    assert _album_cover_url(album) == "http://img/poster.jpg"


def test_album_cover_url_none_when_no_images():
    assert _album_cover_url({"images": []}) is None
    assert _album_cover_url({}) is None


def test_records_for_paths_attaches_album_art(
    sample_artist, sample_album, sample_track, sample_track_file
):
    art = ArtImage(data=b"\xff\xd8\xffjpeg", mime="image/jpeg")

    records, _skipped = records_for_paths(
        paths=[sample_track_file["path"]],
        track_files=[sample_track_file],
        tracks=[sample_track],
        albums_by_id={20: sample_album},
        artists_by_id={10: sample_artist},
        art_by_album_id={20: art},
    )

    assert records[0].art == [art]


def test_records_for_paths_no_art_when_album_missing_from_map(
    sample_artist, sample_album, sample_track, sample_track_file
):
    records, _ = records_for_paths(
        paths=[sample_track_file["path"]],
        track_files=[sample_track_file],
        tracks=[sample_track],
        albums_by_id={20: sample_album},
        artists_by_id={10: sample_artist},
        art_by_album_id={},
    )

    assert records[0].art is None


@pytest.mark.parametrize("releases", [None, [], [{"foreignReleaseId": "r", "monitored": False}]])
def test_an_album_with_no_monitored_release_gets_no_release_id(
    releases, sample_album, sample_artist
):
    album = {**sample_album, "releases": releases}
    keys = [key for key, _ in build_pairs(track={}, album=album, artist=sample_artist)]
    assert "musicbrainz_albumid" not in keys
    assert "musicbrainz_releasegroupid" in keys


def test_a_mark_is_read_as_it_was_made_and_nothing_else_is():
    use = Use("group", "artist é", 2, ("r1", "r2"), ("t1",))
    good = use.mark()
    assert Use.parse(good) == use
    for other in (
        ["", "1", written_value(1), "[", "[]", "[1,2,3,4,5,6]", '["a","b",1,"cd",[],false]']
        + [
            good.replace(*change)
            for change in [
                ('"group"', "[]"),
                ('"group"', "null"),
                ('"r1"', "{}"),
                ('"t1"', "1"),
                (",2,", ",true,"),
                (",2,", ',"2",'),
                ("false", "0"),
            ]
        ]
        + ["[" * 100_000]
    ):
        assert Use.parse(other) is None, other
