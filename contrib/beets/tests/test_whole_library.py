"""A sync of the whole library takes the files of beets' items, wherever they are, and no
others (#989). With the real ``musefs`` and a real beets library."""

import os
import re
import subprocess
from types import SimpleNamespace

import pytest
import test_path_gate
from beets.library import Item, Library
from beets.ui import UserError
from musefs_common import connect, merge_tags, path_value, realpath_key, run_scan
from test_path_gate import MUSEFS_BIN
from test_plugin import FakeConfigView

from beetsplug import _core
from beetsplug.musefs import MusefsPlugin

pytestmark = pytest.mark.musefs_bin
require_binary = test_path_gate.require_binary

SIZE = 400


def flac(padding, mark):
    """A FLAC of ``SIZE`` bytes, whose audio is ``audio_at(padding)`` bytes in."""
    head = b"fLaC\x00\x00\x00\x22" + bytes.fromhex("100010000000000000000ac442f000000000")
    head += bytes(16) + b"\x81" + padding.to_bytes(3, "big") + bytes(padding)
    return head + bytes([mark]) * (SIZE - len(head))


def audio_at(padding):
    return 4 + 4 + 34 + 4 + padding


class World:
    def __init__(self, tmp_path, monkeypatch):
        self.root = tmp_path
        self.music = tmp_path / "music"
        self.music.mkdir()
        self.db = tmp_path / "musefs.db"
        self.library()
        self.plugin = MusefsPlugin()
        self.plugin.config = FakeConfigView({
            "db": str(self.db),
            "fields": {},
            "bin": str(MUSEFS_BIN),
            "autoscan": True,
            "write_path": True,
            "restore_backing": False,
        })
        self.runs, self.said = [], []

        def recorded(binary, db, targets, *, revalidate=False, force=False, prune=False, **kw):
            verb = "revalidate" if revalidate else "scan"
            flags = [name for name, on in (("force", force), ("prune", prune)) if on]
            self.runs.append((" ".join([verb, *flags]), sorted(map(str, targets))))
            return run_scan(
                binary, db, targets, revalidate=revalidate, force=force, prune=prune, **kw
            )

        monkeypatch.setattr("beetsplug.musefs.run_scan", recorded)
        monkeypatch.setattr("beetsplug.musefs.ui.print_", self.said.append)

    def library(self, folder=None):
        self.lib = Library(":memory:", str(folder or self.music))

    def file(self, path, padding=0, mark=1):
        path = self.root / path
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(flac(padding, mark))
        return path

    def item(self, path, title):
        item = Item(path=os.fsencode(path), title=title, album="Album")
        self.lib.add(item)
        return item

    def sync(self, *query, **options):
        self.runs.clear()
        self.said.clear()
        asked = {"db": None, "dry_run": False, "restore_backing": False, "revalidate": False}
        self.plugin._command(self.lib, SimpleNamespace(**{**asked, **options}), query)

    def titles(self):
        """The title of each track, by its path from the root of the test."""
        conn = connect(str(self.db))
        try:
            rows = conn.execute(
                "SELECT backing_path, (SELECT value FROM tags WHERE track_id = tracks.id "
                "AND key = 'title') FROM tracks"
            )
            return {os.path.relpath(path_value(path), self.root): title for path, title in rows}
        finally:
            conn.close()

    def tag(self, path, key, value):
        conn = connect(str(self.db))
        try:
            merge_tags(conn, self.track(conn, path)[0], [(key, value)], [])
            conn.commit()
        finally:
            conn.close()

    def track(self, conn, path):
        return conn.execute(
            "SELECT id, audio_offset, audio_length FROM tracks WHERE backing_path = ?",
            (os.fsencode(os.path.realpath(path)),),
        ).fetchone()

    def dump(self):
        conn = connect(str(self.db))
        try:
            return list(conn.iterdump())
        finally:
            conn.close()


@pytest.fixture
def world(tmp_path, monkeypatch):
    return World(tmp_path, monkeypatch)


def test_a_file_that_beets_does_not_know_is_not_added_and_one_that_is_there_stays(world):
    known, old = world.file("music/known.flac"), world.file("music/old.flac", mark=2)
    world.item(known, "Known")
    run_scan(str(MUSEFS_BIN), str(world.db), str(old))
    world.tag(old, "title", "by hand")
    world.file("music/unknown.flac", mark=3)
    world.sync()
    assert world.titles() == {"music/known.flac": "Known", "music/old.flac": "by hand"}


@pytest.mark.parametrize("folder", ["music", "link-to-music"])
def test_files_outside_the_folder_and_behind_links_are_added_and_kept_up_to_date(world, folder):
    (world.root / "link-to-music").symlink_to(world.music)
    folder = world.root / folder
    world.library(folder)
    inside = world.file("music/inside.flac")
    outside = world.file("elsewhere/outside.flac", mark=2)
    linked, album = world.file("src/linked.flac", mark=3), world.file("src2/album/a.flac", mark=4)
    (world.music / "linked.flac").symlink_to(linked)
    (world.music / "album").symlink_to(album.parent)
    # That the name goes on after the folder's does not make it one in the folder.
    beside = world.file("music2/beside.flac", mark=5)
    for path, title in (
        (folder / "inside.flac", "Inside"),
        (outside, "Outside"),
        (folder / "linked.flac", "Linked"),
        (folder / "album/a.flac", "Album"),
        (beside, "Beside"),
    ):
        world.item(path, title)

    world.sync()
    assert world.titles() == {
        "music/inside.flac": "Inside",
        "elsewhere/outside.flac": "Outside",
        "src/linked.flac": "Linked",
        "src2/album/a.flac": "Album",
        "music2/beside.flac": "Beside",
    }
    world.sync()
    assert world.runs == [("revalidate", [str(folder)])]

    # Each with audio of its own, or musefs takes one for another's song and leaves its track.
    for mark, (path, name) in enumerate((
        (outside, outside),
        (linked, folder / "linked.flac"),
        (album, folder / "album/a.flac"),
        (beside, beside),
    )):
        path.write_bytes(flac(7, 10 + mark))
        world.sync()
        assert world.runs == [("revalidate", [str(folder)]), ("revalidate", [str(name)])]
    inside.write_bytes(flac(7, 9))
    world.sync()
    assert world.runs == [("revalidate", [str(folder)])], "musefs sees to it"
    assert _unchanged(world, inside)


def _unchanged(world, path):
    """Whether ``musefs`` takes the track for fresh, by its own rule."""
    done = subprocess.run(
        [str(MUSEFS_BIN), "revalidate", f"--db={world.db}", "--", str(path)],
        capture_output=True,
        text=True,
        check=True,
    )
    (count,) = re.findall(r"(\d+) unchanged", done.stdout + done.stderr)
    return count == "1"


def _rewritten(path, stat):
    path.write_bytes(flac(20, 2))


def _rewritten_at_the_same_time(path, stat):
    path.write_bytes(flac(20, 2))
    os.utime(path, ns=(stat.st_atime_ns, stat.st_mtime_ns))


def _replaced_at_the_same_time(path, stat):
    other = path.with_name("other")
    other.write_bytes(flac(20, 2))
    os.utime(other, ns=(stat.st_atime_ns, stat.st_mtime_ns))
    os.replace(other, path)


def _longer(path, stat):
    path.write_bytes(flac(20, 2) + b"more")
    os.utime(path, ns=(stat.st_atime_ns, stat.st_mtime_ns))


@pytest.mark.parametrize(
    "change", [_rewritten, _rewritten_at_the_same_time, _replaced_at_the_same_time, _longer]
)
@pytest.mark.parametrize("linked", [False, True], ids=["outside", "linked"])
def test_a_changed_file_outside_the_folder_does_not_stay_stale(world, change, linked):
    path = name = world.file("elsewhere/a.flac")
    if linked:
        name = world.music / "a.flac"
        name.symlink_to(path)
    world.item(name, "Song")
    world.sync()
    before = path.stat()
    change(path, before)
    world.sync()
    conn = connect(str(world.db))
    try:
        _, start, length = world.track(conn, path)
    finally:
        conn.close()
    assert (start, start + length) == (audio_at(20), path.stat().st_size)
    assert _unchanged(world, path)
    assert world.titles() == {"elsewhere/a.flac": "Song"}


def test_as_stored_is_the_rule_of_the_mount(tmp_path, monkeypatch):
    path = tmp_path / "a.flac"
    path.write_bytes(b"x")
    now = path.stat()
    same = [now.st_ino, now.st_size, now.st_mtime_ns, now.st_ctime_ns]
    assert _core.is_as_stored(str(path), *same)
    for n in range(4):
        other = list(same)
        other[n] += 1
        assert not _core.is_as_stored(str(path), *other), n
    assert _core.is_as_stored(str(path), 0, *same[1:]), "no inode was recorded"
    assert not _core.is_as_stored(str(tmp_path / "gone"), *same)
    large = SimpleNamespace(
        st_ino=(1 << 64) - 5, st_size=1, st_mtime_ns=2, st_ctime_ns=3, st_mode=now.st_mode
    )
    monkeypatch.setattr(_core.os, "stat", lambda _: large)
    assert _core.is_as_stored("a", -5, 1, 2, 3)
    assert not _core.is_as_stored("a", -6, 1, 2, 3)


def test_with_the_folder_gone_nothing_is_written(world):
    world.item(world.file("music/a.flac"), "A")
    world.sync()
    world.item(world.file("elsewhere/new.flac", mark=2), "New")
    before = world.dump()
    world.music.rename(world.root / "offline")
    with pytest.raises(UserError, match="cannot read beets' directory"):
        world.sync()
    assert world.runs == []
    assert world.dump() == before


def test_with_an_empty_folder_no_track_is_deleted(world):
    path = world.file("music/a.flac")
    world.item(path, "A")
    world.sync()
    path.unlink()
    world.sync()
    assert world.titles() == {"music/a.flac": "A"}
    assert "musefs: 1 file(s) are missing and were not read" in world.said


@pytest.mark.parametrize("empty", [False, True], ids=["no-store", "empty-file"])
@pytest.mark.parametrize("query", [(), ("title:A",)], ids=["library", "query"])
@pytest.mark.parametrize("items", [False, True], ids=["no-items", "missing-files"])
def test_without_a_store_and_files_there_is_nothing_to_do(world, items, query, empty):
    if empty:
        world.db.touch()
    path = world.music / "a.flac"
    if items:
        world.item(path, "A")
    world.sync(*query)
    assert world.runs == []
    assert world.db.stat().st_size == 0 if empty else not world.db.exists()
    missing = ["musefs: 1 file(s) are missing and were not read"] if items else []
    nothing = f"musefs: nothing to sync, and there is no store at {world.db} yet"
    assert world.said == [*missing, nothing]

    world.music.rmdir()
    with pytest.raises(UserError, match="cannot read beets' directory"):
        world.sync(*query)
    world.file("music/a.flac")
    if not items:
        world.item(path, "A")
    world.sync(*query)
    assert world.titles() == {"music/a.flac": "A"}


def test_a_moved_file_keeps_what_another_tool_wrote(world):
    old = world.file("music/old.flac")
    item = world.item(old, "Song")
    world.sync()
    world.tag(old, "mood", "calm")
    new = world.music / "artist" / "new.flac"
    new.parent.mkdir()
    old.rename(new)
    item.path = os.fsencode(new)
    item.store()
    world.sync()
    assert world.titles() == {"music/artist/new.flac": "Song"}
    assert "calm" in "".join(world.dump())


def test_a_store_of_another_version_is_left_alone(world):
    world.item(world.file("music/a.flac"), "A")
    world.sync()
    conn = connect(str(world.db))
    conn.execute("PRAGMA user_version = 3")
    conn.close()
    with pytest.raises(UserError, match="version"):
        world.sync()
    assert world.runs == []


@pytest.mark.parametrize("link", [False, True], ids=["folder", "link-to-folder"])
@pytest.mark.parametrize("when", ["after-the-look", "after-the-first-run", "between-halves"])
@pytest.mark.parametrize("how", ["library", "query", "hook"])
def test_a_folder_that_comes_in_the_place_of_a_file_meanwhile_is_not_taken(
    world, monkeypatch, how, when, link
):
    """With `--restore-backing`, that would replace the tags of what is in it."""
    paths = [world.file(f"music/{name}.flac", mark=n) for n, name in enumerate("abc", 1)]
    known = world.file("others/known.flac", mark=8)
    for path in paths:
        world.item(path, path.stem)
    if when == "between-halves":
        paths[0].write_bytes(b"cannot be read")
    run_scan(str(MUSEFS_BIN), str(world.db), [str(p) for p in [*paths[1:], known]])
    world.tag(known, "title", "by hand")
    world.file("others/unknown.flac", mark=9)
    last = paths[-1]

    def swap():
        if last.is_file():
            last.unlink()
            if link:
                last.symlink_to(world.root / "others")
            else:
                (world.root / "others").rename(last)

    look, run = world.plugin._files, world.plugin._run_scan

    def looked(items):
        files = look(items)
        if when == "after-the-look":
            swap()
        return files

    def ran(*args, quiet=False, **kwargs):
        result = run(*args, quiet=quiet, **kwargs)
        if when == "after-the-first-run" or (when == "between-halves" and quiet):
            swap()
        return result

    monkeypatch.setattr(world.plugin, "_files", looked)
    monkeypatch.setattr(world.plugin, "_run_scan", ran)
    if how == "hook":
        world.plugin.config._data["restore_backing"] = True
        world.plugin._pending = list(world.lib.items())
        world.plugin._reconcile_pending()
    else:
        world.sync(*(["album:Album"] if how == "query" else []), restore_backing=True)
    assert not last.is_file()
    titles = world.titles()
    # Where it is now, or where it was when the store took it in.
    assert "by hand" in titles.values()
    assert not [path for path in titles if path.endswith("unknown.flac")]


@pytest.mark.parametrize("what", ["no-database", "foreign-journal"])
@pytest.mark.parametrize("how", ["library", "query", "dry-run", "no-autoscan"])
def test_a_store_that_cannot_be_used_is_an_error_message(world, what, how):
    world.item(world.file("music/a.flac"), "A")
    if what == "no-database":
        world.db.write_bytes(b"something else" * 100)
        message = "not a database"
    else:
        world.sync()
        (world.root / "musefs.db-journal").write_text("something else")
        message = "would destroy"
    before = world.db.read_bytes()
    world.plugin.config._data["autoscan"] = how != "no-autoscan"
    # With a query, `musefs` comes first, and the message is its own.
    with pytest.raises(UserError, match=None if how == "query" else message):
        world.sync(*(["title:A"] if how == "query" else []), dry_run=how == "dry-run")
    assert world.db.read_bytes() == before


def test_revalidate_gets_the_folder_and_nothing_else(world):
    world.item(world.file("music/a.flac"), "A")
    outside = world.file("elsewhere/b.flac", mark=2)
    world.item(outside, "B")
    world.sync()
    outside.write_bytes(flac(20, 3))
    world.sync(revalidate=True)
    assert world.runs == [("revalidate prune", [str(world.music)])]


def test_two_names_of_one_file_are_one_target(world):
    world.item(world.file("music/first.flac", mark=2), "First")
    world.sync()
    path = world.file("elsewhere/a.flac")
    link = world.music / "a.flac"
    link.symlink_to(path)
    world.item(path, "A")
    world.item(link, "A")
    assert realpath_key(link) == str(path)
    world.sync()
    assert world.runs[0] == ("scan", [str(path)])
