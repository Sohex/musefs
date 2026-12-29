import itertools
import json
import random
from types import SimpleNamespace

import pytest
from conftest import FakeItem
from musefs_common import SyncStats

from beetsplug import _core


def _item(**kw):
    return FakeItem(b"/m/a.flac", **kw)


def test_read_managed_empty_and_parsed():
    it = _item()
    assert _core.read_managed(it) == ([], True)
    it["musefs_managed_keys"] = '["artist", "x,manual"]'
    assert _core.read_managed(it) == (["artist", "x,manual"], True)


def test_read_managed_reads_an_old_list_whole_or_not_at_all():
    """`x,manual` was one key, and reads as two that something else may have written."""
    it = _item(_media_tag_fields={"grouping", "mb_artistids", "mb_trackid"})
    own = "artist,beets_path,date,grouping,mb_artistids,moodkey,musicbrainz_trackid"
    it["musefs_managed"] = f"{own},x,manual"
    fields = {"mood": "moodkey", "mine": "x,manual"}
    assert _core.read_managed(it, fields) == ([*own.split(","), "x,manual"], True)
    # Where a name is not one of the plugin's, any beside it can be the rest of the same key.
    assert _core.read_managed(it, {"mood": "moodkey"}) == ([], False)
    assert _core.read_managed(it) == ([], False)


def test_an_old_list_is_read_by_the_names_of_its_time():
    """These have another name today, or none, and are to be deleted by the old one."""
    fields = "albumstatus catalognum composer_sort country disctitle encoder initial_key"
    fields += " original_day original_month original_year artists_sort artist_credit"
    it = _item(_media_tag_fields=set(fields.split()))
    raw = {*fields.split(), "artistsort"} - {"artists_sort"}
    it["musefs_managed"] = ",".join(sorted(raw))
    assert _core.read_managed(it) == (sorted(raw), True)


@pytest.mark.parametrize("name", ["year", "month", "day", "genres", "artists", "releasetype"])
def test_an_old_list_has_no_name_that_the_plugin_never_wrote(name):
    """A part of a key that was mapped once, and that beets has a field of the name of."""
    it = _item(_media_tag_fields={"year", "genres", "artists", "albumtypes"})
    it["musefs_managed"] = f"artist,title,{name}"
    assert _core.read_managed(it) == ([], False)
    whole = {"mapped": f"title,{name}"}
    assert _core.read_managed(it, whole) == (["artist", f"title,{name}"], True)
    it["musefs_managed"] = ",".join(sorted(["artist", "title", name]))
    assert _core.read_managed(it, {"mapped": name}) == (sorted(["artist", "title", name]), True)


@pytest.mark.parametrize(
    "fields",
    [
        "albumtype albumtypes artist_sort artists artists_sort comp genre genres mb_albumartistids"
        " mb_artistids mb_trackid rg_track_gain track year month day composer_sort",
        # What later versions of beets do not have.
        "arranger composer genre lyricist",
    ],
)
def test_an_old_list_of_what_the_releases_wrote_is_read_whole(fields):
    names = set(fields.split())
    twins = {"artists": "artist", "genres": "genre", "artists_sort": "artist_sort"}
    raw = {twins.get(name, name) for name in names - {"year", "month", "day"}}
    rename = {"mb_trackid": "musicbrainz_trackid", "rg_track_gain": "replaygain_track_gain"}
    rename["track"] = "tracknumber"
    first = {rename.get(name, name) for name in raw} | {"date", "beets_path"}
    # 1.0.0 did not rename these.
    later = {"artist_sort": "artistsort", "comp": "compilation"}
    it = _item(_media_tag_fields=names - {"arranger", "composer", "genre", "lyricist"})
    for keys in (first, {later.get(key, key) for key in first}):
        it["musefs_managed"] = ",".join(sorted(keys))
        assert _core.read_managed(it) == (sorted(keys), True)


@pytest.mark.parametrize(
    "raw, mapped",
    [
        ("artist,title", "artist,title"),  # two of beets' fields, or the one that is mapped
        ("title,,", "x"),
        ('["artist"]', "x"),
        ('["artist"]', '["title"]'),
        ("title,artist", "x"),  # it was sorted, so these are the parts of one key
        ("artist,artist", "x"),
    ],
)
def test_an_old_list_with_two_readings_or_none_is_not_clear(raw, mapped):
    it = _item()
    it["musefs_managed"] = raw
    assert _core.read_managed(it, {"mapped": mapped}) == ([], False)


@pytest.mark.parametrize("key", ["title,", '["artist"]', "title,artist", "a,,b", ",", " x "])
def test_an_old_list_of_a_mapped_key_is_that_key(key):
    it = _item()
    it["musefs_managed"] = key
    assert _core.read_managed(it, {"mapped": key}) == ([key], True)


@pytest.mark.parametrize("raw", ["title", "7", '{"title": 1}', "[7]", '["title"'])
def test_a_list_that_is_not_one_deletes_nothing(raw):
    it = _item()
    it["musefs_managed_keys"] = raw
    assert _core.read_managed(it) == ([], False)


def test_what_an_older_release_wrote_since_counts_too():
    """After a downgrade there is a list under each name."""
    it = _item()
    it["musefs_managed_keys"] = '["comment"]'
    it["musefs_managed"] = "title"
    assert _core.read_managed(it) == (["comment", "title"], True)
    it["musefs_managed"] = "title,x"
    assert _core.read_managed(it) == (["comment"], False)
    _core.persist_managed([(it, ["title"])])
    assert _core.read_managed(it) == (["title"], True)


def test_an_old_list_that_is_not_clear_deletes_nothing_and_says_so():
    log = []
    it = _item(title="T")
    it["musefs_managed"] = "comment,title,x,manual"
    records, writes = _core.build_records(
        [it],
        fields={},
        stats=SyncStats(),
        write_path=False,
        log=SimpleNamespace(warning=lambda message, *args: log.append(message.format(*args))),
    )
    assert records[0].delete_keys == []
    assert writes[0][1] == ["title"]
    assert len(log) == 1 and "1 track(s)" in log[0]


def test_format_managed_sorts_and_dedupes():
    assert _core.format_managed(["title", "artist", "artist"]) == '["artist", "title"]'


def test_persist_managed_writes_flexattr_via_store():
    it = _item()
    _core.persist_managed([(it, ["artist", "title"])])
    assert it.musefs_managed_keys == '["artist", "title"]'
    assert it.stored == 1


def test_build_records_delete_keys_and_union_persist():
    it = _item(title="T", artist="A")
    it["musefs_managed_keys"] = json.dumps([
        "artist",
        "title",
        "grouping",
    ])  # grouping was managed before
    records, writes = _core.build_records([it], fields={}, stats=SyncStats(), write_path=False)
    rec = records[0]
    assert rec.delete_keys == ["grouping"]  # dropped from M -> delete
    assert ("title", "T") in rec.pairs and ("artist", "A") in rec.pairs
    item, managed = writes[0]
    assert item is it
    # UNION: grouping stays in musefs_managed as a tombstone so the delete sticks
    assert set(managed) == {"title", "artist", "grouping"}


def test_build_records_clears_deletes_and_tombstones_of_what_was_restored():
    there, gone = _item(title="T"), FakeItem(b"/m/gone.flac", title="T")
    for it in (there, gone):
        it["musefs_managed"] = "comment,title"
    records, writes = _core.build_records(
        [there, gone],
        fields={},
        stats=SyncStats(),
        write_path=False,
        restored={"/m/a.flac"},
    )
    assert [record.delete_keys for record in records] == [[], ["comment"]]
    assert [managed for _, managed in writes] == [["title"], ["comment", "title"]]


def test_build_records_beets_path_is_managed():
    it = _item(title="T", destination=b"Artist/Album/01 T.flac")
    records, writes = _core.build_records([it], fields={}, stats=SyncStats(), write_path=True)
    assert "beets_path" in {k for k, _ in records[0].pairs}
    assert "beets_path" in writes[0][1]


def test_a_key_that_only_changed_its_case_is_not_deleted():
    it = _item(mapped="v")
    it["musefs_managed_keys"] = '["title"]'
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


def test_an_old_list_takes_no_longer_the_more_ways_there_are_to_read_its_start():
    names = [f"x{n:04}" for n in range(3000)]
    pairs = [",".join(pair) for pair in zip(names, names[1:])]
    it = _item()
    it["musefs_managed"] = ",".join(names)
    assert _core.read_managed(it, {key: key for key in names}) == (names, True)
    fields = {key: key for key in [*names, *pairs]}
    assert _core.read_managed(it, fields) == ([], False)
    it["musefs_managed"] = ",".join([*names, "y"])
    assert _core.read_managed(it, fields) == ([], False)


def test_an_old_list_is_read_as_by_trying_every_way():
    rng = random.Random(0)
    for _ in range(3000):
        mapped = {",".join(rng.choices("abc", k=rng.randint(1, 3))) for _ in range(3)}
        own = set(rng.choices("abc", k=2))
        raw = ",".join(rng.choices("abc", k=rng.randint(1, 6)))
        names = raw.split(",")
        ways = []
        for cuts in itertools.product([False, True], repeat=len(names) - 1):
            keys = [names[0]]
            for cut, name in zip(cuts, names[1:]):
                keys = [*keys, name] if cut else [*keys[:-1], f"{keys[-1]},{name}"]
            if keys == sorted(set(keys)) and set(keys) <= own | mapped:
                ways.append(keys)
        assert _core._split_old_list(raw, own, mapped) == (ways[0] if len(ways) == 1 else None)
