"""mutagen over the files `emit_composition_fixtures` serves (#777): each held its
metadata in several representations at once, and every value was then edited in
the store. An old value found here survived in a representation musefs did not
rewrite."""

import glob
import json
import os

import mutagen.flac
import mutagen.id3
import mutagen.mp4
import mutagen.oggopus
import mutagen.wave

BASE = os.path.join(os.environ["MUSEFS_INTEROP_DIR"], "composition")


def _everything(path):
    """Every tag value mutagen finds in the file, as one searchable string."""
    # The MP3 fixtures hold no decodable MPEG frames, so read their tag alone.
    reader = {
        ".flac": mutagen.flac.FLAC,
        ".mp3": mutagen.id3.ID3,
        ".m4a": mutagen.mp4.MP4,
        ".opus": mutagen.oggopus.OggOpus,
        ".wav": mutagen.wave.WAVE,
    }[os.path.splitext(path)[1]]
    f = reader(path)
    tags = f if isinstance(f, mutagen.id3.ID3) else f.tags
    if isinstance(tags, mutagen.id3.ID3):
        return "\n".join(repr(frame) for frame in tags.values())
    return "\n".join(repr(item) for item in dict(tags).items())


def test_only_the_edited_values_are_left():
    with open(os.path.join(BASE, "manifest.json")) as fh:
        manifest = json.load(fh)
    assert {os.path.splitext(row["file"])[1] for row in manifest} == {
        ".flac",
        ".m4a",
        ".mp3",
        ".opus",
        ".wav",
    }
    for row in manifest:
        found = _everything(os.path.join(BASE, row["file"]))
        assert row["present"], row["name"]
        for value in row["present"]:
            assert value in found, f"{row['name']}: {value!r} missing from {found}"
        for value in row["gone"]:
            assert value not in found, f"{row['name']}: stale {value!r} in {found}"


def _raw(path, atom):
    """The bytes of one tag of an M4A, as mutagen finds it."""
    with open(path, "rb") as fh:
        ilst = mutagen.mp4.Atoms(fh).path(b"moov", b"udta", b"meta", b"ilst")[-1]
        (found,) = [child for child in ilst.children if child.name == atom]
        ok, data = found.read(fh)
        assert ok
        return data


def test_an_m4a_is_served_with_the_tags_that_musefs_has_no_name_for():
    """In the file as it is served before any edit (#932)."""
    originals = glob.glob(os.path.join(BASE, "*.original.m4a"))
    assert len(originals) == 4
    for original in originals:
        before = mutagen.mp4.MP4(original).tags
        after = mutagen.mp4.MP4(original.replace(".original.", ".unedited.")).tags
        for atom in ("\xa9nrt", "\xa9pub", "desc", "ldes", "\xa9mvn", "\xa9mvi", "rtng"):
            assert before[atom], atom
            assert after.get(atom) == before[atom], atom
        # mutagen does not show the codes that say which language each text is in.
        texts = _raw(original, b"sdes")
        assert b"\x15\xc7In English" in texts and b"\x1a\x41En fran" in texts
        assert _raw(original.replace(".original.", ".unedited."), b"sdes") == texts
        # The limit: the names to sort by are left out.
        assert before["soar"]
        assert "soar" not in after
