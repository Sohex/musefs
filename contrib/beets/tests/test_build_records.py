import os

import pytest
from musefs_common import SyncStats
from musefs_common.contract import normalize_rows

from beetsplug import _core


def test_build_records_maps_fields(fake_item):
    item = fake_item(b"/m/a.flac", title="T", artist="A", genre=["Rock", "Pop"])
    stats = SyncStats()
    records, _ = _core.build_records([item], fields=None, stats=stats)
    assert len(records) == 1
    # The whole mapping, so an extra or duplicated pair fails too. Values per
    # key compare as a set, which is how the store treats them. `beets_path` is
    # the fake's destination (its own path) with the extension stripped.
    assert normalize_rows(records[0].pairs) == {
        "title": ["T"],
        "artist": ["A"],
        "genre": ["Pop", "Rock"],
        "beets_path": ["m/a"],
    }
    assert records[0].art is None


def test_build_records_reads_album_art(fake_item, fake_album, tmp_path):
    cover = tmp_path / "cover.jpg"
    cover_bytes = b"\xff\xd8\xff" + b"\x00" * 16
    cover.write_bytes(cover_bytes)
    album = fake_album(artpath=str(cover).encode())
    item = fake_item(b"/m/a.flac", album=album, title="T")
    stats = SyncStats()
    records, _ = _core.build_records([item], fields=None, stats=stats)
    (img,) = records[0].art
    assert img.data == cover_bytes
    assert img.mime == "image/jpeg"
    assert img.picture_type == 3
    assert img.description == ""
    assert stats.skipped_art == 0


def test_build_records_counts_unreadable_art_once(fake_item, fake_album):
    album = fake_album(artpath=b"/does/not/exist.jpg")
    items = [fake_item(b"/m/a.flac", album=album), fake_item(b"/m/b.flac", album=album)]
    stats = SyncStats()
    records, _ = _core.build_records(items, fields=None, stats=stats)
    assert all(r.art is None for r in records)
    # Cached per realpath, so a shared missing cover counts once (legacy behavior).
    assert stats.skipped_art == 1


def test_build_records_counts_oversized_art_once(fake_item, fake_album, tmp_path):
    from musefs_common.constants import MAX_ART_BYTES

    cover = tmp_path / "big.jpg"
    cover.write_bytes(b"\xff\xd8\xff" + b"\x00" * (MAX_ART_BYTES + 1))
    album = fake_album(artpath=str(cover).encode())
    items = [fake_item(b"/m/a.flac", album=album), fake_item(b"/m/b.flac", album=album)]
    stats = SyncStats()
    records, _ = _core.build_records(items, fields=None, stats=stats)
    assert all(r.art is None for r in records)
    assert stats.skipped_art == 1


def _skipped(fake_item, fake_album, cover):
    """What is said of ``cover``, the cover of a FLAC and an M4A."""
    album = fake_album(artpath=os.fsencode(cover))
    items = [fake_item(b"/m/a.flac", album=album), fake_item(b"/m/b.m4a", album=album)]
    stats, skipped = SyncStats(), {}
    records, _ = _core.build_records(items, fields=None, stats=stats, skipped_covers=skipped)
    assert all(r.art is None for r in records)
    assert stats.skipped_art == 1
    ((path, reason),) = skipped.items()
    assert path == os.path.realpath(cover)
    return reason


@pytest.mark.parametrize(
    ("size", "shown"),
    [(16_711_681, "16.0"), (16 * 1024 * 1024, "16.0"), (30_000_000, "28.7")],
)
def test_build_records_says_how_large_a_cover_is(fake_item, fake_album, tmp_path, size, shown):
    cover = tmp_path / "big.webp"
    with open(cover, "wb") as fh:
        fh.truncate(size)
    reason = _skipped(fake_item, fake_album, cover)
    assert reason.startswith(f"is too large ({shown} MiB, the limit is 15.9 MiB) and was left out.")
    assert "`maxwidth`" in reason


def test_build_records_takes_a_cover_at_the_limit(fake_item, fake_album, tmp_path):
    cover = tmp_path / "big.jpg"
    cover.write_bytes(b"\xff\xd8\xff".ljust(16_711_680, b"\0"))
    album = fake_album(artpath=os.fsencode(cover))
    stats, skipped = SyncStats(), {}
    records, _ = _core.build_records(
        [fake_item(b"/m/a.flac", album=album)], fields=None, stats=stats, skipped_covers=skipped
    )
    assert records[0].art
    assert skipped == {}
    assert stats.skipped_art == 0


def test_build_records_says_why_a_cover_cannot_be_read(fake_item, fake_album, tmp_path):
    reason = _skipped(fake_item, fake_album, tmp_path / "gone.jpg")
    assert reason == "can't be read (No such file or directory) and was left out"
    reason = _skipped(fake_item, fake_album, tmp_path)
    assert reason == "can't be read (Is a directory) and was left out"


@pytest.mark.parametrize("ext", ["m4a", "m4b", "M4A"])
@pytest.mark.parametrize(
    ("data", "taken"),
    [
        (b"\xff\xd8\xff" + bytes(16), True),
        (b"\x89PNG\r\n\x1a\n" + bytes(16), True),
        (b"RIFF\0\0\0\0WEBP" + bytes(16), False),
        (b"unknown", False),
    ],
    ids=["jpeg", "png", "webp", "unknown"],
)
def test_build_records_gives_an_m4a_only_a_jpeg_or_png(
    fake_item, fake_album, tmp_path, ext, data, taken
):
    cover = tmp_path / "cover"
    cover.write_bytes(data)
    album = fake_album(artpath=str(cover).encode())
    m4as = [fake_item(f"/m/{n}.{ext}".encode(), album=album, title="T") for n in range(2)]
    stats, skipped = SyncStats(), {}
    records, _ = _core.build_records(
        [*m4as, fake_item(b"/m/a.flac", album=album)],
        fields=None,
        stats=stats,
        skipped_covers=skipped,
    )
    assert [bool(r.art) for r in records] == [taken, taken, True]
    assert ("title", "T") in records[0].pairs
    assert set(skipped) == (set() if taken else {os.path.realpath(cover)})
    assert stats.skipped_art == (0 if taken else 1)  # once, not for each track


class _RecordingLog:
    """Duck-typed stand-in for the plugin's logger."""

    def __init__(self):
        self.warnings = []

    def warning(self, *args):
        self.warnings.append(args)


def test_build_records_writes_beets_path_stripping_extension(fake_item):
    item = fake_item(b"/m/a.flac", title="T", destination=b"Artist/Album/01 Song.flac")
    stats = SyncStats()
    records, _ = _core.build_records([item], fields=None, stats=stats)
    assert ("beets_path", "Artist/Album/01 Song") in records[0].pairs


def test_build_records_omits_beets_path_when_write_path_false(fake_item):
    item = fake_item(b"/m/a.flac", title="T", destination=b"Artist/Album/01 Song.flac")
    stats = SyncStats()
    records, _ = _core.build_records([item], fields=None, stats=stats, write_path=False)
    assert all(k != "beets_path" for k, _ in records[0].pairs)


def test_build_records_skips_beets_path_on_error_and_warns(fake_item):
    item = fake_item(b"/m/a.flac", title="T", destination_raises=True)
    log = _RecordingLog()
    stats = SyncStats()
    records, _ = _core.build_records([item], fields=None, stats=stats, log=log)
    assert all(k != "beets_path" for k, _ in records[0].pairs)
    assert ("title", "T") in records[0].pairs  # other tags still sync
    assert log.warnings  # a warning was emitted


def test_build_records_beets_path_is_utf8_safe_for_non_unicode_paths(fake_item):
    # A non-UTF-8 byte must normalize to valid UTF-8 (U+FFFD), never a lone
    # surrogate that SQLite's TEXT encoder would reject.
    item = fake_item(b"/m/a.flac", destination=b"Art\xffist/Album/01 Song.flac")
    stats = SyncStats()
    records, _ = _core.build_records([item], fields=None, stats=stats)
    value = dict(records[0].pairs)["beets_path"]
    value.encode("utf-8")  # must not raise
    # Replaced, not dropped: the byte's position stays visible in the value. What
    # it becomes depends on the filesystem encoding: under UTF-8 the byte decodes
    # to a lone surrogate, which must become U+FFFD; under a single-byte encoding
    # such as Latin-1 it decodes to a real character, which is already valid.
    decoded = os.fsdecode(b"\xff")
    expected = "\ufffd" if decoded == "\udcff" else decoded
    assert value == f"Art{expected}ist/Album/01 Song"


def test_build_records_uses_real_beets_destination(tmp_path):
    # Exercises the REAL beets API (not FakeItem), so the default test tier
    # covers item.destination(relative_to_libdir=True), not just our decode.
    from beets.library import Item, Library

    lib = Library(":memory:", directory=str(tmp_path))
    # beets 2.12 dropped the path_formats constructor arg (it now derives from
    # config); assigning the attribute works across versions.
    lib.path_formats = [("default", "$artist/$album/$track $title")]
    item = Item(artist="AC/DC", album="Back in Black", title="Hells Bells", track=1)
    item.path = b"/music/x.flac"  # supplies the .flac extension
    lib.add(item)  # assigns an id and binds the library, required by destination()
    stats = SyncStats()
    records, _ = _core.build_records([item], fields=None, stats=stats)
    # beets sanitizes "AC/DC" -> "AC_DC" and zero-pads $track; we strip ".flac".
    assert ("beets_path", "AC_DC/Back in Black/01 Hells Bells") in records[0].pairs


def test_opening_a_real_library_writes_nothing_to_the_working_directory(tmp_path, monkeypatch):
    # beets backs a database up before each migration, next to its path, and an
    # in-memory library's path is the literal ":memory:" — so the copies landed in
    # whatever directory the suite ran from. conftest turns the backups off.
    from beets.library import Library

    cwd = tmp_path / "cwd"
    cwd.mkdir()
    monkeypatch.chdir(cwd)
    Library(":memory:", directory=str(tmp_path / "library"))
    assert sorted(os.listdir(cwd)) == []
