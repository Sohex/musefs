"""A file that several of Lidarr's albums use stays in the store as long as one does (#887).

A Lidarr whose albums get a download of their own or that of another album, one after the
other or at once, are deleted with their files or without, and are added again, with another
tool that edits the tracks in between. After each change only the album it was about is
synced. Then each file that Lidarr has must have its track, whichever album that sync was
of, and each edit must be on some track. Once all albums were synced, no track is left of a
file that no album has or was kept for. With the real ``musefs``.
``MUSEFS_SHARED_SEED`` has the seeds to run, with spaces between."""

from __future__ import annotations

import contextlib
import json
import os
import random

import pytest
from musefs_common import (
    connect,
    merge_tags,
    path_value,
    replace_tags,
    tags_for_track,
    track_id_for_path,
)
from test_overlap import Client, Lidarr
from test_path_gate import _musefs_bin

from musefs_lidarr import sync
from musefs_lidarr.cli_sync import run
from musefs_lidarr.mapping import MANAGED_KEY, MANAGED_VALUE

pytestmark = pytest.mark.musefs_bin

SEEDS = [int(s) for s in os.environ.get("MUSEFS_SHARED_SEED", "0 1 2 3 4 42").split()]
STEPS = 25


class World:
    def __init__(self, tmp_path, tags):
        self.lidarr = Lidarr(tmp_path)
        self.db, self.tags, self.edits = str(tmp_path / "musefs.db"), tags, 0
        self.edited = set()  # the edits that a track has to have
        self.users = {}  # the albums that have each file, or were the last to
        self.kept = set()  # the files of albums that went from Lidarr, and they did not

    def sync(self, *argv, **event):
        env = {
            "MUSEFS_DB": self.db,
            "MUSEFS_BIN": str(_musefs_bin()),
            "MUSEFS_LIDARR_URL": "http://lidarr.local",
            "MUSEFS_LIDARR_API_KEY": "secret",
            "MUSEFS_LIDARR_TAGS": self.tags,
            **event,
        }
        client = Client(self.lidarr, 0)
        client._answer = lambda make: make()
        argv = ["--skip-lidarr-preflight", *argv]
        assert run(argv, env, client_factory=lambda _: client) == 0

    def files(self, album):
        files = [file for file in self.lidarr.files.values() if file["albumId"] == album]
        return {os.path.realpath(file["path"]) for file in files}

    def in_use(self):
        return {path for album in self.lidarr.albums for path in self.files(album)}

    def import_(self, album):
        added = "|".join(map(str, self.lidarr.links[album]))
        self.sync(
            Lidarr_EventType="AlbumDownload", Lidarr_AddedTrackPaths=added, **self.ids(album)
        )

    def ids(self, album):
        of = self.lidarr.albums[album]
        return {
            "Lidarr_Album_Id": str(album),
            "Lidarr_Album_MBId": of["foreignAlbumId"],
            "Lidarr_Artist_Id": str(of["artistId"]),
        }

    def share(self, album, other):
        """The album's tracks are those of the other's downloads now."""
        theirs = [os.path.realpath(link) for link in self.lidarr.links[other]]
        self.lidarr.upgrade(album)
        for link, path in zip(self.lidarr.links[album], theirs):
            link.unlink()
            link.symlink_to(path)

    def delete(self, album, *, files):
        event = self.ids(album)
        if files:
            self.lidarr.delete(album)
        else:
            self.kept |= self.files(album)
            del self.lidarr.albums[album]
            rest = self.lidarr.files.items()
            self.lidarr.files = {n: file for n, file in rest if file["albumId"] != album}
        event["Lidarr_Artist_DeletedFiles"] = str(files)
        self.sync(Lidarr_EventType="AlbumDeleted", **event)

    def only_of(self, album):
        """The files that go with the album: those it has, and those it was the last to have,
        whose tracks stay if nothing shows that others took their place."""
        mbid = self.lidarr.albums[album]["foreignAlbumId"]
        others = {path for one in self.lidarr.albums if one != album for path in self.files(one)}
        return {path for path, last in self.users.items() if mbid in last} - self.kept - others

    def lose_edits_of(self, paths):
        """A track that goes with its files takes its edit along, as the docs say."""
        stored = self.stored()
        self.edited -= {stored.get(path) for path in paths}

    def stored(self):
        """The path of each track, and its edit, if it has one."""
        conn = connect(self.db)
        try:
            rows = conn.execute("SELECT id, backing_path FROM tracks").fetchall()
            tags = {
                path_value(path): {tag.key: tag.value for tag in tags_for_track(conn, track_id)}
                for track_id, path in rows
            }
        finally:
            conn.close()
        return {path: of.get("mood") for path, of in tags.items()}

    def edit(self, path, key="mood"):
        self.edits += 1
        before = self.stored()[path]
        conn = connect(self.db)
        try:
            (track_id,) = conn.execute(
                "SELECT id FROM tracks WHERE backing_path = ?", (os.fsencode(path),)
            ).fetchone()
            merge_tags(conn, track_id, [(key, f"edit {self.edits}")], [])
            conn.commit()
        finally:
            conn.close()
        if key == "mood":
            self.edited.discard(before)
            self.edited.add(f"edit {self.edits}")

    def as_1_3_0_left_it(self):
        """The rows as the plugin wrote them then: three ids under other names, and nothing
        in the marker of who uses the file."""
        names = {
            "musicbrainz_trackid": "musicbrainz_releasetrackid",
            "musicbrainz_releasetrackid": "musicbrainz_trackid",
            "musicbrainz_releasegroupid": "musicbrainz_albumid",
        }
        with contextlib.closing(connect(self.db)) as conn:
            for (track_id,) in conn.execute("SELECT id FROM tracks").fetchall():
                tags = [
                    (names.get(tag.key, tag.key), tag.value)
                    for tag in tags_for_track(conn, track_id)
                    if tag.key not in ("musicbrainz_albumid", MANAGED_KEY)
                ]
                replace_tags(conn, track_id, [*tags, (MANAGED_KEY, MANAGED_VALUE)])
            conn.commit()

    @contextlib.contextmanager
    def unreadable(self, paths):
        for path in paths:
            os.chmod(path, 0)
        try:
            yield
        finally:
            for path in paths:
                os.chmod(path, 0o644)

    def check(self):
        now = {}
        for album, of in self.lidarr.albums.items():
            for path in self.files(album):
                now.setdefault(path, set()).add(of["foreignAlbumId"])
        self.users.update(now)
        stored = self.stored()
        assert self.in_use() - set(stored) == set(), "gone from the store"
        assert self.kept - set(stored) == set(), "gone, though the files were kept"
        if self.tags == "keep":
            assert self.edited <= set(stored.values()), "an edit is lost"
        else:
            self.edited &= set(stored.values())


@pytest.mark.parametrize("tags", ["keep", "replace"])
@pytest.mark.parametrize("seed", SEEDS)
def test_a_file_stays_as_long_as_an_album_uses_it(seed, tags, tmp_path):
    rng = random.Random(seed)
    world = World(tmp_path, tags)
    lidarr = world.lidarr
    world.sync("--all")
    if seed % 2:
        world.as_1_3_0_left_it()
    world.check()
    done = []
    steps = ["share"] * 4 + ["upgrade"] * 4 + ["edit"] * 4 + ["delete", "keep", "again", "all"]
    steps += ["share unread"] * 2
    for _ in range(STEPS):
        what, album = rng.choice(steps), rng.choice(sorted(lidarr.albums))
        other = rng.choice(sorted(lidarr.albums))
        done.append((what, album, other))
        if what == "share" and other != album:
            world.share(album, other)
            world.import_(album)
        elif what == "share unread" and other != album:
            world.share(album, other)
            with world.unreadable(world.files(other)):
                world.sync("--all")
        elif what == "upgrade":
            lidarr.upgrade(album)
            world.import_(album)
        elif what == "edit":
            world.edit(rng.choice(sorted(world.files(album))))
        elif what in ("delete", "keep") and len(lidarr.albums) > 3:
            if what == "delete":
                world.lose_edits_of(world.only_of(album))
            world.delete(album, files=what == "delete")
        elif what == "again":
            event, alone = world.ids(album), world.only_of(album)
            again = lidarr.add_again(album, lidarr.delete(album))
            world.import_(again)
            world.lose_edits_of(alone)
            world.sync(Lidarr_EventType="AlbumDeleted", Lidarr_Artist_DeletedFiles="True", **event)
        elif what == "all":
            world.sync("--all")
        try:
            world.check()
        except AssertionError:
            print(*done, sep="\n")
            raise


def test_no_track_is_left_of_a_file_that_was_shared(tmp_path):
    """Two albums use one file, and get their own one after the other."""
    world = World(tmp_path, "keep")
    world.sync("--all")
    # Of one artist and of two, and each has one recording on all its tracks or several.
    for album, other in [(1, 4), (1, 2), (2, 3), (4, 5)]:
        world.share(album, other)
        world.import_(album)
        for one in (other, album):
            world.lidarr.upgrade(one)
            world.import_(one)
            world.check()
    world.sync("--all")
    left = set(world.stored()) - world.in_use()
    assert left == set()


@pytest.mark.parametrize("other", [4, 2, 5])  # of the same artist, and of another
def test_all_notes_who_uses_a_file_that_it_does_not_give_its_tags(other, tmp_path):
    world = World(tmp_path, "keep")
    world.sync("--all")
    world.share(other, 1)
    if other == 5:  # and it is all that this other has
        world.delete(2, files=True)
    world.sync("--all")
    world.lidarr.upgrade(1)
    world.import_(1)
    world.check()


@pytest.mark.parametrize("before", ["1.3.0", "2.0.0"])
@pytest.mark.parametrize("gone", [1, 2])
def test_a_file_that_cannot_be_read_keeps_its_albums(before, gone, tmp_path):
    """One album comes to share the files of another while nothing can read them. Then either
    goes, and the other still has them."""
    world = World(tmp_path, "keep")
    world.sync("--all")
    if before == "1.3.0":
        world.as_1_3_0_left_it()
    files = world.files(1)
    world.edit(min(files))
    world.share(2, 1)
    with world.unreadable(files):
        world.sync("--all")
    world.delete(gone, files=True)
    world.check()
    assert files <= set(world.stored())


def test_a_folder_in_the_place_of_a_file_is_not_scanned(tmp_path):
    world = World(tmp_path, "keep")
    world.sync("--all")
    before = world.stored()
    path = min(world.files(1))
    song = os.path.join(path, "not asked for.flac")
    with open(path, "rb") as file:
        data = file.read()
    os.unlink(path)
    os.mkdir(path)
    with open(song, "wb") as file:
        file.write(data)
    world.sync("--all")
    world.import_(1)
    assert world.stored() == before


def test_what_goes_with_an_artist_is_not_what_another_uses(tmp_path):
    world = World(tmp_path, "keep")
    world.sync("--all")
    world.share(2, 1)
    world.import_(2)
    gone = world.files(4)
    event = {"Lidarr_Artist_MBId": "artist-2", "Lidarr_Artist_DeletedFiles": "True"}
    for album in (1, 4):
        world.lidarr.delete(album)
    world.sync(Lidarr_EventType="ArtistDeleted", Lidarr_Artist_Id="2", **event)
    world.check()
    assert not gone & set(world.stored())


@pytest.mark.parametrize("change", ["Lidarr", "another tool"])
def test_an_album_with_another_id_by_now_is_still_the_same(change, tmp_path):
    """MusicBrainz merges release groups, and another tool can write what it likes."""
    world = World(tmp_path, "keep")
    world.sync("--all")
    old = world.files(1)
    if change == "Lidarr":
        world.lidarr.albums[1]["foreignAlbumId"] = "group-11"
    else:
        for path in old:
            world.edit(path, "musicbrainz_releasegroupid")
    world.import_(1)
    world.lidarr.upgrade(1)
    world.import_(1)
    world.check()
    assert not old & set(world.stored())


@pytest.mark.parametrize("both", [True, False])
def test_one_all_is_enough_for_artists_that_shared_a_file(both, tmp_path):
    """What it writes to the track in one artist's turn is no reason to leave it in that of
    the other."""
    world = World(tmp_path, "keep")
    world.sync("--all")
    shared = world.files(1)
    world.share(2, 1)
    world.import_(2)
    world.lidarr.upgrade(2)
    if both:
        world.lidarr.upgrade(1)
    world.sync("--all")
    world.check()
    if not both:
        world.lidarr.upgrade(1)
        world.import_(1)
    assert not shared & set(world.stored())


def test_the_last_to_use_a_file_has_no_other_whatever_its_tags_say(tmp_path):
    world = World(tmp_path, "keep")
    world.sync("--all")
    before = world.files(2)
    for path in world.files(1):
        world.edit(path)
    world.share(2, 1)
    world.import_(2)
    assert before <= set(world.stored()), "the other track is that of album 1"
    world.lidarr.upgrade(1)
    world.import_(1)
    world.import_(2)
    world.check()
    assert not before & set(world.stored())


@pytest.mark.parametrize("artist", [False, True])
def test_an_album_that_has_a_file_no_more_does_not_keep_the_edits_from_the_other(artist, tmp_path):
    """Its own sync sees that it has the file no more, but another still does."""
    world = World(tmp_path, "keep")
    world.sync("--all")
    (old, _) = sorted(world.files(1))
    world.share(4, 1)
    world.import_(4)
    if artist:  # Lidarr has it, but no file for it, and no event says so
        files = world.lidarr.files.items()
        world.lidarr.files = {n: file for n, file in files if file["albumId"] != 4}
    else:
        world.lidarr.upgrade(4)
    world.sync("--all")
    world.edit(old)
    world.lidarr.upgrade(1)
    world.import_(1)
    assert "edit 1" in {world.stored()[path] for path in world.files(1)}
    world.delete(4, files=True)
    world.check()


def test_what_was_changed_goes_to_one_other_file_only(tmp_path):
    """The old one stays for an album that has none in its place, and gets one later."""
    world = World(tmp_path, "keep")
    world.sync("--all")
    (old, _) = sorted(world.files(1))
    world.share(2, 1)
    world.import_(2)
    files = dict(world.lidarr.files)
    world.lidarr.files = {n: file for n, file in files.items() if file["albumId"] != 2}
    world.sync("--all")
    world.edit(old)
    world.lidarr.upgrade(1)
    world.import_(1)
    assert old in world.stored()
    world.lidarr.upgrade(2)
    world.import_(2)
    edited = {path for path, edit in world.stored().items() if edit}
    assert len(edited) == 1 and edited <= world.files(1)
    assert old not in world.stored()


@pytest.mark.parametrize("tags", ["keep", "replace"])
def test_a_track_without_the_mark_itself_is_not_the_plugins(tags, tmp_path):
    world = World(tmp_path, tags)
    world.sync("--all")
    old = world.files(2)
    conn = connect(world.db)
    conn.execute("DELETE FROM tags WHERE key = ? AND value = ?", (MANAGED_KEY, MANAGED_VALUE))
    conn.commit()
    conn.close()
    world.lidarr.upgrade(2)
    world.import_(2)
    assert old <= set(world.stored())
    world.delete(1, files=True)
    world.check()


@pytest.mark.parametrize("mark", [[[], "x", 1, [], [], False], ["a", None, 1, [], [], False]])
def test_a_mark_that_no_sync_made_is_passed_over(mark, tmp_path):
    world = World(tmp_path, "keep")
    world.sync("--all")
    conn = connect(world.db)
    for path in world.in_use():
        value = json.dumps(mark, separators=(",", ":"))
        merge_tags(
            conn,
            track_id_for_path(conn, path),
            [(MANAGED_KEY, MANAGED_VALUE), (MANAGED_KEY, value)],
            [],
        )
    conn.commit()
    conn.close()
    world.sync("--all")
    world.check()


def test_a_link_that_leads_elsewhere_within_a_sync_does_not_stop_it(tmp_path, monkeypatch):
    world = World(tmp_path, "keep")
    world.sync("--all")
    (link, _) = world.lidarr.links[1]
    ends = [os.path.realpath(path) for path in (link, world.lidarr.links[2][0])]
    records_for_paths = sync.records_for_paths

    def then_change(**given):
        found = records_for_paths(**given)
        link.unlink()
        link.symlink_to(ends[0])
        ends.reverse()
        return found

    monkeypatch.setattr(sync, "records_for_paths", then_change)
    world.import_(1)
    world.sync("--all")
    assert world.in_use() <= set(world.stored())
