"""A sync replaces another name of a field if, and only if, both go to one place in the file.

What goes where is read from served files with mutagen, and not from the tables that say which
names are of one field: those are what is judged."""

import shutil

import mutagen
import pytest
import test_e2e
from musefs_common import connect, run_scan
from musefs_common.store import (
    M4A_NAMES,
    NATIVE_NAMES,
    VORBIS_NAMES,
    merge_tags,
    replace_tags,
    tags_for_track,
)
from test_e2e import MUSEFS, _ffmpeg_gen, _mounted

pytestmark = pytest.mark.e2e
_require_tools = test_e2e._require_tools

TABLES = (NATIVE_NAMES, M4A_NAMES, VORBIS_NAMES)
NAMES = {"ORIGINAL YEAR"} | {n for t in TABLES for key, names in t.items() for n in (key, *names)}
SPELLINGS = sorted({spelled for n in NAMES for spelled in (n, n.lower(), n.upper())})


def _lower(name):
    """As the store compares keys: only ASCII letters have another case."""
    return name.encode().lower()


@pytest.mark.parametrize("ext", ["mp3", "wav", "m4a", "flac", "opus"])
def test_a_sync_replaces_what_is_in_the_same_place_of_the_file(ext, tmp_path):
    music, db, mnt = tmp_path / "music", tmp_path / "musefs.db", tmp_path / "mnt"
    music.mkdir()
    mnt.mkdir()
    plain = tmp_path / f"plain.{ext}"
    _ffmpeg_gen(plain, 330)
    for at in range(len(SPELLINGS)):
        shutil.copy(plain, music / f"{at}.{ext}")
    run_scan(MUSEFS, str(db), str(music))
    conn = connect(str(db))
    tracks = [row[0] for row in conn.execute("SELECT id FROM tracks ORDER BY id")]
    assert len(tracks) == len(SPELLINGS)
    for at, (track, name) in enumerate(zip(tracks, SPELLINGS, strict=True)):
        replace_tags(conn, track, [("title", str(at)), (name, "1999")])
    conn.commit()

    place = {}
    with _mounted(mnt, db, "$title"):
        for path in mnt.rglob(f"*.{ext}"):
            names = {name.lower() for name in mutagen.File(path).tags.keys()}
            title = {n for n in names if n in ("tit2", "\xa9nam", "title")}
            for name in names - title:
                assert place.setdefault(SPELLINGS[int(path.stem)], name) == name, "one place each"
    served = {name for name in SPELLINGS if name in place}
    assert served == {n for n in SPELLINGS if n.isascii() or ext not in ("flac", "opus")}

    track = tracks[0]
    for written in sorted(served):
        replace_tags(conn, track, [(name, "old") for name in SPELLINGS])
        merge_tags(conn, track, [(written, "new")], [])
        kept = {tag.key for tag in tags_for_track(conn, track) if tag.value == "old"}
        # A key in another case is the same key to the store, wherever it goes.
        gone = {n for n in served if place[n] == place[written] or _lower(n) == _lower(written)}
        if ext == "m4a" and written.lower() == "originaldate":
            gone |= {n for n in served if n.lower() == "original year"}
        assert served - kept == gone, written
    conn.close()
