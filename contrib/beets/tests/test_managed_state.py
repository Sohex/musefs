import json

from conftest import FakeItem
from musefs_common import SyncStats

from beetsplug import _core


def _item(**kw):
    return FakeItem(b"/m/a.flac", **kw)


def test_read_managed_empty_and_parsed():
    it = _item()
    assert _core.read_managed(it) == []
    it["musefs_managed"] = '["artist", "x,manual"]'
    assert _core.read_managed(it) == ["artist", "x,manual"]


def test_read_managed_takes_from_an_old_list_only_what_is_the_plugins():
    """`x,manual` was one key, and reads as two that something else may have written."""
    it = _item(_media_tag_fields={"grouping", "mb_artistids", "mb_trackid"})
    it["musefs_managed"] = (
        "artist,beets_path,date,grouping,mb_artistids,musicbrainz_trackid,moodkey,x,manual"
    )
    own = ["artist", "beets_path", "date", "grouping", "mb_artistids", "musicbrainz_trackid"]
    assert _core.read_managed(it) == own
    fields = {"mood": "moodkey", "mine": "x,manual"}
    assert _core.read_managed(it, fields) == [*own, "moodkey"]


def test_format_managed_sorts_and_dedupes():
    assert _core.format_managed(["title", "artist", "artist"]) == '["artist", "title"]'


def test_persist_managed_writes_flexattr_via_store():
    it = _item()
    _core.persist_managed([(it, ["artist", "title"])])
    assert it.musefs_managed == '["artist", "title"]'
    assert it.stored == 1


def test_build_records_delete_keys_and_union_persist():
    it = _item(title="T", artist="A")
    it["musefs_managed"] = json.dumps([
        "artist",
        "title",
        "grouping",
    ])  # grouping was managed before
    records, writes = _core.build_records(
        [it], fields={}, stats=SyncStats(), write_path=False, restore_backing=False
    )
    rec = records[0]
    assert rec.delete_keys == ["grouping"]  # dropped from M -> delete
    assert ("title", "T") in rec.pairs and ("artist", "A") in rec.pairs
    item, managed = writes[0]
    assert item is it
    # UNION: grouping stays in musefs_managed as a tombstone so the delete sticks
    assert set(managed) == {"title", "artist", "grouping"}


def test_build_records_restore_backing_clears_deletes_and_tombstones():
    it = _item(title="T")
    it["musefs_managed"] = "title,grouping"
    records, writes = _core.build_records(
        [it], fields={}, stats=SyncStats(), write_path=False, restore_backing=True
    )
    assert records[0].delete_keys == []
    assert set(writes[0][1]) == {"title"}


def test_build_records_beets_path_is_managed():
    it = _item(title="T", destination=b"Artist/Album/01 T.flac")
    records, writes = _core.build_records(
        [it], fields={}, stats=SyncStats(), write_path=True, restore_backing=False
    )
    assert "beets_path" in {k for k, _ in records[0].pairs}
    assert "beets_path" in writes[0][1]


def test_a_key_that_only_changed_its_case_is_not_deleted():
    it = _item(mapped="v")
    it["musefs_managed"] = '["title"]'
    records, writes = _core.build_records(
        [it], fields={"mapped": "Title"}, stats=SyncStats(), write_path=False
    )
    assert records[0].pairs == [("Title", "v")]
    assert records[0].delete_keys == []


def test_a_field_mapped_to_beets_path_is_the_only_one_there():
    it = _item(mapped="mine", destination=b"Artist/01.flac")
    records, _ = _core.build_records([it], fields={"mapped": "beets_path"}, stats=SyncStats())
    assert records[0].pairs == [("beets_path", "mine")]


def test_the_tags_that_an_older_version_made_of_a_list_are_removed():
    it = _item(
        _media_tag_fields={"mb_artistid", "mb_artistids"},
        mb_artistid="1",
        mb_artistids=["1", "2"],
    )
    it["musefs_managed"] = "mb_artistids,musicbrainz_artistid"
    records, _ = _core.build_records([it], fields={}, stats=SyncStats(), write_path=False)
    assert records[0].pairs == [("musicbrainz_artistid", "1"), ("musicbrainz_artistid", "2")]
    assert records[0].delete_keys == ["mb_artistids"]
