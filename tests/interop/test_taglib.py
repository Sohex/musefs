"""TagLib over the files that the mutagen tests read (#919). Many players use it, and it
can read a file differently. What it cannot show is listed here, and a test fails if that
list is no longer right."""

import base64
import glob
import json
import os

import mutagen.flac
import mutagen.id3
import mutagen.mp4
import mutagen.oggopus
import mutagen.wave
import taglib
from test_mutagen_roundtrip import COVR_JPEG, COVR_PNG, MANIFEST_FILES, PICTURES

BASE = os.environ["MUSEFS_INTEROP_DIR"]
COMPOSITION = os.path.join(BASE, "composition")

# TagLib's names for the picture types that the fixtures have.
PICTURE_TYPES = {3: "Front Cover", 4: "Back Cover", 5: "Leaflet Page", 6: "Media"}

# Tags of the M4A fixtures whose values are not in TagLib's list of properties. Of the first
# three it says only that they are there. The others have the name of a standard tag that the
# file has too, and it lists that one.
MP4_NOT_LISTED = [
    "ldes",
    "\xa9nrt",
    "\xa9pub",
    "----:com.apple.iTunes:BPM",
    "----:com.apple.iTunes:bpm",
    "----:com.apple.iTunes:tracknumber",
]


def _json(*path):
    with open(os.path.join(BASE, *path)) as fh:
        return json.load(fh)


def _read(path):
    """The tags, the names of what has no property, and the pictures, as TagLib finds them."""
    with taglib.File(path) as f:
        return dict(f.tags), sorted(f.unsupported), f.complex_properties("PICTURE")


def _basics(pictures):
    """The fields that most formats have. An M4A has no type and no description."""
    fields = ("data", "mimeType", "pictureType", "description")
    return [tuple(p.get(field) for field in fields) for p in pictures]


def _by_mutagen(path):
    """The pictures as mutagen finds them, and the values that TagLib does not list."""
    ext = os.path.splitext(path)[1]
    if ext == ".m4a":
        tags = mutagen.mp4.MP4(path).tags
        mimes = {
            mutagen.mp4.MP4Cover.FORMAT_JPEG: "image/jpeg",
            mutagen.mp4.MP4Cover.FORMAT_PNG: "image/png",
        }
        pictures = [(bytes(c), mimes[c.imageformat], None, None) for c in tags["covr"]]
        values = [v for key in MP4_NOT_LISTED for v in tags[key]]
        return pictures, [v.decode() if isinstance(v, bytes) else v for v in values]
    if ext in (".mp3", ".wav"):
        tags = mutagen.id3.ID3(path) if ext == ".mp3" else mutagen.wave.WAVE(path).tags
        found = tags.getall("APIC")
        # Of several values in one comment, it lists the first.
        not_listed = [v for frame in tags.getall("COMM") for v in frame.text[1:]]
    else:
        not_listed = []
        if ext == ".flac":
            found = mutagen.flac.FLAC(path).pictures
        else:
            blocks = mutagen.oggopus.OggOpus(path).get("metadata_block_picture", [])
            found = [mutagen.flac.Picture(base64.b64decode(b)) for b in blocks]
    return [(p.data, p.mime, PICTURE_TYPES[p.type], p.desc) for p in found], not_listed


def test_the_tags_of_the_store_are_served():
    manifest = _json("manifest.json")
    assert sorted(row["file"] for row in manifest) == sorted(MANIFEST_FILES)
    for row in manifest:
        tags, _, _ = _read(os.path.join(BASE, row["file"]))
        expected = {"TITLE": [row["title"]], "ARTIST": [row["artist"]]}
        if row["file"] == "out_rifx.wav":
            # TagLib finds no tags in a big-endian WAV, nor in the source of this one.
            assert _read(os.path.join(BASE, row["source_file"]))[0] == {}
            expected = {}
        assert tags == expected, row["file"]


def test_every_field_of_a_picture_is_served():
    pictures = _read(os.path.join(BASE, "out.flac"))[2]
    sizes = [(p["width"], p["height"], p["colorDepth"], p["numColors"]) for p in pictures]
    assert sizes == [p[4:] for p in PICTURES]
    expected = [(data, mime, PICTURE_TYPES[kind], desc) for data, mime, kind, desc, *_ in PICTURES]
    for file in ("out.flac", "out.mp3", "out_multi.mp3"):
        assert _basics(_read(os.path.join(BASE, file))[2]) == expected, file
    assert _basics(_read(os.path.join(BASE, "out.m4a"))[2]) == [
        (COVR_JPEG, "image/jpeg", None, None),
        (COVR_PNG, "image/png", None, None),
    ]


def test_binary_tags_are_found():
    """TagLib shows the text of the MusicBrainz ID, and of the others that they are there."""
    manifest = _json("binary_manifest.json")
    tags, others, _ = _read(os.path.join(BASE, manifest["mp3"]["file"]))
    assert tags["MUSICBRAINZ_TRACKID"] == [manifest["mp3"]["mb_trackid"]]
    assert others == ["GEOB", "POPM", "PRIV"]
    tags, _, _ = _read(os.path.join(BASE, manifest["mp4"]["file"]))
    assert manifest["mp4"]["freeform_key"].rpartition(":")[2] in tags


def test_only_the_edited_values_are_left():
    manifest = _json("composition", "manifest.json")
    assert {os.path.splitext(row["file"])[1] for row in manifest} == {
        ".flac",
        ".m4a",
        ".mp3",
        ".opus",
        ".wav",
    }
    with_pictures = set()
    for row in manifest:
        path = os.path.join(COMPOSITION, row["file"])
        tags, others, pictures = _read(path)
        by_mutagen, not_listed = _by_mutagen(path)
        listed = [value for values in tags.values() for value in values]
        assert row["present"], row["name"]
        missing = [value for value in row["present"] if value not in listed]
        assert sorted(missing) == sorted(not_listed), row["name"]
        found = repr((tags, others, pictures))
        for value in row["gone"]:
            assert value not in found, f"{row['name']}: stale {value!r} in {found}"
        assert _basics(pictures) == by_mutagen, row["name"]
        if pictures:
            with_pictures.add(os.path.splitext(path)[1])
    assert with_pictures == {".flac", ".m4a", ".mp3", ".opus", ".wav"}


def test_an_unedited_m4a_has_the_tags_of_its_original():
    originals = glob.glob(os.path.join(COMPOSITION, "*.original.m4a"))
    assert len(originals) == 4
    for original in originals:
        tags, others, pictures = _read(original)
        # musefs takes this one from the keyed metadata, which TagLib does not read.
        assert "COMMENT" not in tags
        tags["COMMENT"] = ["Keyed Comment"]
        assert _read(original.replace(".original.", ".unedited.")) == (tags, others, pictures)
