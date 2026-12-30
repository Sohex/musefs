"""A credit that is edited in beets or in Picard replaces the one that the file had (#937).

The files have credits of their own, in the frames that Picard and beets write. mutagen reads
what is served."""

import os
import shutil
from pathlib import Path

import mutagen
import pytest
import test_e2e
from musefs_common import SyncStats, connect, path_param, run_scan, sync_one
from musefs_common.store import replace_tags
from mutagen.id3 import TIPL, TIT2, TMCL
from test_e2e import MUSEFS, _ffmpeg_gen, _mounted

from beetsplug import _core

pytestmark = pytest.mark.e2e
_require_tools = test_e2e._require_tools

PICARD = Path(__file__).parents[2] / "picard"
INVOLVED = [["arranger", "Old"], ["producer", "Ann"], ["lighting", "Lee"]]
MUSICIANS = [["guitar", "Bo"], ["performer", "Cy"]]


class Library:
    """One song in a store, with syncs from beets and Picard."""

    def __init__(self, tmp_path, ext, involved, musicians=MUSICIANS):
        self.tmp_path, self.db = tmp_path, tmp_path / "musefs.db"
        self.song = tmp_path / "music" / f"song.{ext}"
        self.song.parent.mkdir()
        plain = tmp_path / f"plain.{ext}"
        _ffmpeg_gen(plain, 330)
        shutil.copy(plain, self.song)
        file = mutagen.File(self.song)
        if file.tags is None:
            file.add_tags()
        file.tags.clear()
        file.tags.add(TIT2(encoding=3, text=["song"]))
        file.tags.add(TIPL(encoding=1, people=involved))
        file.tags.add(TMCL(encoding=1, people=musicians))
        file.save()
        run_scan(MUSEFS, str(self.db), str(self.song.parent))

    def beets(self, item):
        stats = SyncStats()
        records, managed = _core.build_records([item], stats=stats, write_path=False)
        conn = connect(str(self.db))
        for record in records:
            sync_one(conn, record, stats, dry_run=False, merge=True)
        conn.commit()
        conn.close()
        assert stats.synced == 1, stats.summary()
        for each, keys in managed:
            each[_core.MANAGED_FLEXATTR] = _core.format_managed(keys)

    def picard(self, **tags):
        from musefs._core import map_fields

        class Metadata:
            def rawitems(self):
                return [(name.replace("__", ":"), values) for name, values in tags.items()]

        conn = connect(str(self.db))
        where = (path_param(os.path.realpath(self.song)),)
        (track,) = conn.execute("SELECT id FROM tracks WHERE backing_path = ?", where).fetchone()
        replace_tags(conn, track, map_fields(Metadata()))
        conn.commit()
        conn.close()

    def served(self):
        """The credits in each frame, and the custom tags."""
        mnt = self.tmp_path / "mnt"
        mnt.mkdir(exist_ok=True)
        with _mounted(mnt, self.db, "served"):
            (path,) = [p for p in mnt.rglob("*") if p.is_file()]
            tags = mutagen.File(path).tags
        frames = {
            frame: sorted(list(pair) for pair in tags[frame].people)
            for frame in ("TIPL", "TMCL")
            if frame in tags
        }
        custom = {f.desc: list(f.text) for f in tags.getall("TXXX")}
        return {**frames, **custom}


@pytest.fixture(params=["mp3", "wav"])
def ext(request, monkeypatch):
    monkeypatch.syspath_prepend(str(PICARD))
    return request.param


def _arrangers(*names):
    """The field for them. A beets before 2.0 may have the singular alone, with one name."""
    from beets.library import Item

    if "arrangers" in Item._media_tag_fields:
        return {"arrangers": list(names)}
    return {"arranger": names[0] if names else ""}


SCANNED = {
    "TIPL": [["arranger", "Old"], ["producer", "Ann"]],
    "TMCL": [["guitar", "Bo"], ["lighting", "Lee"], ["performer", "Cy"]],
}


def test_beets_replaces_and_removes_the_arranger_and_leaves_the_rest(ext, tmp_path):
    from beets.library import Item

    library = Library(tmp_path, ext, INVOLVED)
    assert library.served() == SCANNED
    item = Item(path=os.fsencode(library.song), title="song", **_arrangers("New", "Newer"))
    library.beets(item)
    names = ["New", "Newer"] if "arrangers" in _arrangers() else ["New"]
    by_beets = [*(["arranger", name] for name in names), ["producer", "Ann"]]
    assert library.served() == {**SCANNED, "TIPL": by_beets}
    item.update(_arrangers())
    library.beets(item)
    assert library.served() == {**SCANNED, "TIPL": [["producer", "Ann"]]}


def test_beets_leaves_an_arranger_that_it_did_not_write(ext, tmp_path):
    from beets.library import Item

    library = Library(tmp_path, ext, INVOLVED)
    library.beets(Item(path=os.fsencode(library.song), title="other"))
    assert library.served() == SCANNED


def test_picard_replaces_and_removes_every_credit(ext, tmp_path):
    library = Library(tmp_path, ext, INVOLVED)
    library.picard(
        title=["song"], arranger=["A"], producer=["B"], engineer=["C"], mixer=["D"],
        djmixer=["E"], performer__guitar=["F"], performer=["G"],
    )  # fmt: skip
    assert library.served() == {
        "TIPL": [
            ["DJ-mix", "E"], ["arranger", "A"], ["engineer", "C"], ["mix", "D"], ["producer", "B"]
        ],
        "TMCL": [["guitar", "F"], ["performer", "G"]],
    }  # fmt: skip
    library.picard(title=["song"], producer=["B"])
    assert library.served() == {"TIPL": [["producer", "B"]]}


def test_credits_that_are_stored_whole_are_served_as_they_were(ext, tmp_path):
    """The exception that the guarantee names: here, a producer without a name."""
    from beets.library import Item

    involved = [["arranger", "Old"], ["producer", ""]]
    library = Library(tmp_path, ext, involved)
    whole = {"TIPL": involved, "TMCL": MUSICIANS}
    assert library.served() == whole
    library.beets(Item(path=os.fsencode(library.song), title="song", **_arrangers("New")))
    assert library.served() == {**whole, "arranger": ["New"]}
    library.picard(title=["song"], producer=["B"])
    assert library.served() == {**whole, "producer": ["B"]}
