import re
from pathlib import Path

import pytest
from conftest import insert_track, text_tags

from musefs_common import connect
from musefs_common.store import (
    M4A_NAMES,
    NATIVE_NAMES,
    VORBIS_NAMES,
    merge_tags,
    replace_tags,
    tags_for_track,
)


def test_merge_overwrites_managed_keeps_unmanaged(db_path):
    conn = connect(db_path)
    try:
        tid = insert_track(conn, "/m/a.flac")
        # Baseline B (as a scan would seed it).
        replace_tags(
            conn,
            tid,
            [("artist", "Old"), ("comment", "keep me"), ("replaygain_track_gain", "-3.00 dB")],
        )
        # M overrides artist + replaygain, does not mention comment.
        merge_tags(
            conn, tid, [("artist", "New"), ("replaygain_track_gain", "-7.50 dB")], delete_keys=[]
        )
        conn.commit()
        tags = text_tags(conn, tid)
        assert tags["artist"] == ["New"]  # M wins
        assert tags["comment"] == ["keep me"]  # unmanaged B persists
        assert tags["replaygain_track_gain"] == ["-7.50 dB"]
    finally:
        conn.close()


def test_merge_delete_keys_suppresses_backing(db_path):
    conn = connect(db_path)
    try:
        tid = insert_track(conn, "/m/b.flac")
        replace_tags(conn, tid, [("artist", "Band"), ("comment", "drop me")])
        # M keeps artist; comment was managed before and is now dropped.
        merge_tags(conn, tid, [("artist", "Band")], delete_keys=["comment"])
        conn.commit()
        tags = text_tags(conn, tid)
        assert tags["artist"] == ["Band"]
        assert "comment" not in tags  # suppressed
    finally:
        conn.close()


def test_merge_multivalue_ordinals_contiguous(db_path):
    conn = connect(db_path)
    try:
        tid = insert_track(conn, "/m/c.flac")
        merge_tags(conn, tid, [("artist", "A"), ("artist", "B"), ("genre", "Rock")], delete_keys=[])
        conn.commit()
        ords = conn.execute(
            "SELECT ordinal FROM tags WHERE track_id=? AND key='artist' ORDER BY ordinal", (tid,)
        ).fetchall()
        assert [o[0] for o in ords] == [0, 1]  # 0..n per key
        assert text_tags(conn, tid)["artist"] == ["A", "B"]
    finally:
        conn.close()


def test_merge_preserves_binary_tags(db_path):
    conn = connect(db_path)
    try:
        tid = insert_track(conn, "/m/d.flac")
        # A scanner-written binary tag sharing key 'comment' (value_blob NOT NULL).
        conn.execute(
            "INSERT INTO tags (track_id, key, value, value_blob, ordinal) VALUES (?, ?, '', ?, 1)",
            (tid, "comment", b"\x00\x01"),
        )
        merge_tags(conn, tid, [("comment", "text")], delete_keys=[])
        conn.commit()
        # Binary row survives; text row added.
        bin_rows = conn.execute(
            "SELECT key, value, value_blob, ordinal FROM tags "
            "WHERE track_id=? AND value_blob IS NOT NULL",
            (tid,),
        ).fetchall()
        assert bin_rows == [("comment", "", b"\x00\x01", 1)]
        assert text_tags(conn, tid)["comment"] == ["text"]
    finally:
        conn.close()


def test_merge_replaces_case_variant_scan_key(db_path):
    """A scan seeds an unmapped Vorbis key in the file's native (upper) case;
    the plugin's lowercase canonical key must replace it, not coexist (#407)."""
    conn = connect(db_path)
    try:
        tid = insert_track(conn, "/m/e.flac")
        # Scanner-seeded row, native FLAC Vorbis case (uppercase).
        replace_tags(conn, tid, [("LABEL", "New Friends")])
        # Plugin sync writes the canonical lowercase key for the same field.
        merge_tags(conn, tid, [("label", "New Friends")], delete_keys=[])
        conn.commit()
        rows = conn.execute(
            "SELECT key, value FROM tags WHERE track_id=? AND value_blob IS NULL", (tid,)
        ).fetchall()
        # Exactly one row survives (no LABEL/label duplicate that renders twice).
        assert rows == [("label", "New Friends")]
    finally:
        conn.close()


def test_merge_delete_keys_clears_case_variant(db_path):
    """delete_keys must also clear a scan-seeded case variant of the named key."""
    conn = connect(db_path)
    try:
        tid = insert_track(conn, "/m/f.flac")
        replace_tags(conn, tid, [("LABEL", "Old")])
        merge_tags(conn, tid, [], delete_keys=["label"])
        conn.commit()
        rows = conn.execute(
            "SELECT key FROM tags WHERE track_id=? AND value_blob IS NULL", (tid,)
        ).fetchall()
        assert rows == []
    finally:
        conn.close()


@pytest.mark.parametrize("fmt", ["flac", "mp3", "m4a", "opus", "vorbis", "oggflac", "wav"])
def test_a_key_replaces_the_other_names_of_the_same_field(fmt, db_path):
    """A store of 1.x has the field of an MP3 or an M4A under its name in the file. The mount
    makes one field of both, which would have the old value beside the new one. Where a file
    has a place for each they are two fields, and one is not to be deleted for the other."""
    tables = {"mp3": NATIVE_NAMES, "wav": NATIVE_NAMES, "m4a": M4A_NAMES}
    own = tables.get(fmt, VORBIS_NAMES)
    conn = connect(db_path)
    pairs = {
        (k, n) for t in (NATIVE_NAMES, M4A_NAMES, VORBIS_NAMES) for k, v in t.items() for n in v
    }
    # Each replaces the other, whichever is written.
    pairs |= {(native, canonical) for canonical, native in pairs}
    for at, (written, there) in enumerate(sorted(pairs)):
        same = there in own.get(written, ()) or written in own.get(there, ())
        for removed in (False, True):
            track = insert_track(conn, f"/m/{at}/{removed}", fmt)
            replace_tags(conn, track, [(there, "old"), ("TIT2", "stays")])
            merge_tags(conn, track, [] if removed else [(written, "new")], [written])
            left = [(tag.key, tag.value) for tag in tags_for_track(conn, track)]
            want = [("TIT2", "stays")] + ([] if removed else [(written, "new")])
            if not same:
                want.append((there, "old"))
            assert sorted(left) == sorted(want), (written, there)
    conn.close()


@pytest.mark.parametrize("fmt", ["mp3", "wav", "m4a", "flac"])
def test_the_second_date_of_an_m4a_goes_with_the_first_and_not_the_other_way(fmt, db_path):
    conn = connect(db_path)
    track = insert_track(conn, "/m/a", fmt)
    replace_tags(conn, track, [("ORIGINAL YEAR", "1998")])
    merge_tags(conn, track, [("originaldate", "1999")], [])
    second = {} if fmt == "m4a" else {"ORIGINAL YEAR": ["1998"]}
    assert text_tags(conn, track) == {"originaldate": ["1999"], **second}
    merge_tags(conn, track, [("ORIGINAL YEAR", "2000")], [])
    assert text_tags(conn, track) == {"originaldate": ["1999"], "ORIGINAL YEAR": ["2000"]}
    conn.close()


def test_the_names_of_frames_are_not_those_of_an_m4a():
    assert (M4A_NAMES["label"], M4A_NAMES["key"]) == ((), ("initialkey",))
    assert "musicbrainz_workid" in M4A_NAMES


def test_every_field_with_another_name_in_files_is_known():
    """The table of the mount, against the one here: a field that is missing here is served
    with its old value beside the new one."""
    source = Path(__file__).parents[3] / "musefs-format" / "src" / "tagmap.rs"
    # These had their key in 1.3.0 already, so no store has them under another name.
    old = """title artist album albumartist genre date composer grouping tracknumber discnumber
        comment lyrics copyright isrc lyricist conductor musicbrainz_albumid musicbrainz_artistid
        bpm compilation""".split()
    entry = r'key: "(\w+)",\s+id3: Id3Slot::(?:Text\(b|Txxx\()"([^"]+)"\),.*?vorbis: "(\w+)"'
    entries = re.findall(entry, source.read_text(), re.DOTALL)
    assert len(entries) > 50
    for key, id3, vorbis in entries:
        if key not in old and id3.lower() != key:
            assert id3 in NATIVE_NAMES.get(key, ()), key
        if key not in old and vorbis.lower() != key:
            assert vorbis in VORBIS_NAMES.get(key, ()), key


@pytest.mark.parametrize("fmt", ["mp3", "wav", "m4a", "flac"])
def test_only_the_case_of_ascii_letters_is_ignored(fmt, db_path):
    """As the mount and SQLite do. The first letter is the sign for kelvin, whose lowercase is
    a plain ``k``."""
    conn = connect(db_path)
    try:
        tid = insert_track(conn, "/m/a.x", fmt=fmt)
        replace_tags(conn, tid, [("key", "Am"), ("initialkey", "Am")])
        merge_tags(conn, tid, [("\u212aey", "mine")], delete_keys=[])
        there = {"key": ["Am"], "initialkey": ["Am"]}
        assert text_tags(conn, tid) == {**there, "\u212aey": ["mine"]}
        merge_tags(conn, tid, [], delete_keys=["\u212aEY"])
        assert text_tags(conn, tid) == there
    finally:
        conn.close()
