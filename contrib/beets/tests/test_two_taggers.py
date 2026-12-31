"""beets and Picard write the same track, in either order.

Two names of the same thing are one field if the file has one place for them, and else two:
then a sync of beets leaves Picard's alone. mutagen reads what is served."""

import os
import shutil
from pathlib import Path

import mutagen
import pytest
import test_e2e
from musefs_common import SyncStats, connect, path_param, run_scan, sync_one
from musefs_common.store import replace_tags
from test_e2e import MUSEFS, _ffmpeg_gen, _mounted

from beetsplug import _core

pytestmark = pytest.mark.e2e
_require_tools = test_e2e._require_tools

PICARD = Path(__file__).parents[2] / "picard"
NAMES = {
    "mp3": ("TKEY", "TPE4"),
    "wav": ("TKEY", "TPE4"),
    "m4a": tuple(f"----:com.apple.iTunes:{n}" for n in ("initialkey", "REMIXER", "REMIXERS")),
}
VORBIS = ("KEY", "INITIALKEY", "REMIXER")


class FromPicard:
    def rawitems(self):
        return [("key", ["Am"]), ("remixer", ["by Picard"])]


def _served(tmp_path, db, ext):
    """Each of the names that the file has, with its values."""
    mnt = tmp_path / "mnt"
    mnt.mkdir(exist_ok=True)
    with _mounted(mnt, db, "served"):
        (path,) = [p for p in mnt.rglob("*") if p.is_file()]
        tags = mutagen.File(path).tags or {}
        found = {name: tags[name] for name in NAMES.get(ext, VORBIS) if name in tags}
    text = {name: getattr(values, "text", values) for name, values in found.items()}
    return {
        name.rpartition(":")[2]: [v.decode() if isinstance(v, bytes) else str(v) for v in values]
        for name, values in text.items()
    }


@pytest.mark.parametrize("ext", ["flac", "opus", "ogg", "mp3", "wav", "m4a"])
def test_beets_and_picard_write_the_same_track(ext, tmp_path, monkeypatch):
    monkeypatch.syspath_prepend(str(PICARD))
    from beets.library import Item
    from musefs._core import map_fields as map_picard

    music, db = tmp_path / "music", tmp_path / "musefs.db"
    music.mkdir()
    plain = tmp_path / f"plain.{ext}"
    _ffmpeg_gen(plain, 330)
    song = music / f"song.{ext}"
    shutil.copy(plain, song)
    run_scan(MUSEFS, str(db), str(music))
    item = Item(path=os.fsencode(song))

    def beets(**fields):
        item.update(fields)
        stats = SyncStats()
        records, managed = _core.build_records([item], stats=stats, write_path=False)
        conn = connect(str(db))
        for record in records:
            sync_one(conn, record, stats, dry_run=False, merge=True)
        conn.commit()
        conn.close()
        for each, keys in managed:
            each[_core.MANAGED_FLEXATTR] = _core.format_managed(keys)

    def picard():
        conn = connect(str(db))
        where = (path_param(os.path.realpath(song)),)
        (track,) = conn.execute("SELECT id FROM tracks WHERE backing_path = ?", where).fetchone()
        replace_tags(conn, track, map_picard(FromPicard()))
        conn.commit()
        conn.close()

    by_beets = {"initial_key": "C", "remixers": ["by beets"]}
    beets(**by_beets)
    of_beets = {
        "mp3": {"TKEY": ["C"], "TPE4": ["by beets"]},
        "wav": {"TKEY": ["C"], "TPE4": ["by beets"]},
        "m4a": {"initialkey": ["C"], "REMIXERS": ["by beets"]},
    }.get(ext, {"INITIALKEY": ["C"], "REMIXER": ["by beets"]})
    assert _served(tmp_path, db, ext) == of_beets

    # Picard replaces all tags.
    picard()
    of_picard = {
        "mp3": {"TKEY": ["Am"], "TPE4": ["by Picard"]},
        "wav": {"TKEY": ["Am"], "TPE4": ["by Picard"]},
        "m4a": {"initialkey": ["Am"], "REMIXER": ["by Picard"]},
    }.get(ext, {"KEY": ["Am"], "REMIXER": ["by Picard"]})
    assert _served(tmp_path, db, ext) == of_picard

    # beets takes the places that it shares, and leaves the others.
    beets()
    left = {"m4a": {"REMIXER": ["by Picard"]}, "mp3": {}, "wav": {}}.get(ext, {"KEY": ["Am"]})
    assert _served(tmp_path, db, ext) == {**of_beets, **left}

    beets(initial_key="", remixers=[])
    assert _served(tmp_path, db, ext) == left
