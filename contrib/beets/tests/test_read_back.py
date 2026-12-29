"""What a player reads from a file that musefs serves is what beets itself would have written.

Each file is tagged twice with a value in every field that beets writes: once by beets, and
once by a sync to the store, over a file without tags. ``mediafile``, which beets reads and
writes files with, reads both."""

import os
import shutil

import pytest

pytest.importorskip("beets")

from beets.library import Item  # noqa: E402
from mediafile import MediaFile  # noqa: E402
from musefs_common import SyncStats, connect, run_scan, sync_one  # noqa: E402
from test_e2e import MUSEFS, _ffmpeg_gen, _mounted, _require_tools  # noqa: E402, F401

from beetsplug import _core  # noqa: E402

pytestmark = pytest.mark.e2e

FORMATS = ["flac", "mp3", "m4a", "opus", "ogg", "wav"]  # mediafile does not read Ogg FLAC
# Fields that beets does not find in the served file. Take one out when it reads: the test fails
# until then. An arranger belongs in a frame with other credits (#937).
UNREAD = {"mp3": {"arrangers"}, "wav": {"arrangers"}}
# Not text: an integer, a float or a list of times.
NUMBERS = {
    "track": 3, "tracktotal": 9, "disc": 1, "disctotal": 2, "bpm": 120, "comp": True,
    "year": 2001, "month": 2, "day": 3,
    "original_year": 1999, "original_month": 4, "original_day": 5,
    "rg_track_gain": -6.5, "rg_album_gain": -5.25, "rg_track_peak": 0.5, "rg_album_peak": 0.75,
    "r128_track_gain": -512, "r128_album_gain": -256,
}  # fmt: skip


def _values(day):
    """A value for every field. Those that share a tag have the same first one."""
    values = {}
    for field in sorted(Item._media_tag_fields):
        if field in NUMBERS:
            values[field] = NUMBERS[field]
        elif isinstance(Item._type(field).null, (list, tuple)) or field in _core.TWINS:
            singular = _core.TWINS.get(field, field)
            values[field] = [f"{singular} one", f"{singular} two"]
        else:
            values[field] = f"{field} one" if field in _core.TWINS.values() else f"a {field}"
    if "artists" in values:  # beets has it since 2.0
        values["artist"] = " feat. ".join(values["artists"])
    values["day"] = values["original_day"] = day
    return values


def _read(path):
    file = MediaFile(str(path))
    return {field: getattr(file, field) for field in sorted(Item._media_tag_fields)}


@pytest.mark.parametrize("day", [3, 0], ids=["whole dates", "dates without a day"])
@pytest.mark.parametrize("ext", FORMATS)
def test_a_served_file_reads_as_beets_would_have_written_it(ext, day, tmp_path):
    music, by_beets = tmp_path / "music", tmp_path / f"by-beets.{ext}"
    music.mkdir()
    song = music / f"song.{ext}"
    _ffmpeg_gen(song, 330)
    MediaFile(str(song)).delete()
    shutil.copy(song, by_beets)
    values = _values(day)
    item = Item(path=os.fsencode(by_beets), **values)
    item.write()

    db, mnt = tmp_path / "musefs.db", tmp_path / "mnt"
    mnt.mkdir()
    run_scan(MUSEFS, str(db), str(music))
    item = Item(path=os.fsencode(song), **values)
    stats = SyncStats()
    records, _ = _core.build_records([item], stats=stats, write_path=False)
    conn = connect(str(db))
    for record in records:
        sync_one(conn, record, stats, dry_run=False, merge=True)
    conn.commit()
    conn.close()
    assert stats.synced == 1, stats.summary()

    want = _read(by_beets)
    with _mounted(mnt, db, "served"):
        (served,) = [p for p in mnt.rglob("*") if p.is_file()]
        got = _read(served)
    wrong = {f: (want[f], got[f]) for f in want if want[f] != got[f]}
    unread = UNREAD.get(ext, set()) & set(want)
    assert unread <= set(wrong), f"these read now: {sorted(unread - set(wrong))}"
    wrong = {f: pair for f, pair in wrong.items() if f not in unread}
    assert not wrong, "\n" + "\n".join(
        f"{f}: beets {w!r}, served {g!r}" for f, (w, g) in wrong.items()
    )
