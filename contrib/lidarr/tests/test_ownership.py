"""What another tool has written to a track is never lost to a sync (#845, #846, #856).

A Lidarr that upgrades, renames, deletes and adds again, with another tool that edits the
tracks in between, or within a sync, right after its scan, and one sync at a time. After
each, every track in the store is known: which file it is of, and whose tags and pictures
it has. In both link modes and with both settings of
``MUSEFS_LIDARR_TAGS``, with the real ``musefs``.
``MUSEFS_OWNERSHIP_SEED`` has the seeds to run, with spaces between."""

from __future__ import annotations

import os
import random

import pytest
from musefs_common import (
    connect,
    merge_tags,
    path_value,
    replace_tags,
    replace_track_art,
    run_scan,
    tags_for_track,
    track_id_for_path,
    upsert_art,
)
from test_overlap import FLAC, Client, Lidarr
from test_path_gate import _musefs_bin

from musefs_lidarr import sync as sync_module
from musefs_lidarr.cli_sync import run
from musefs_lidarr.mapping import MANAGED_KEY

pytestmark = pytest.mark.musefs_bin

SEEDS = [int(s) for s in os.environ.get("MUSEFS_OWNERSHIP_SEED", "0 1 2").split()]
STEPS = 22


class World:
    def __init__(self, tmp_path, hardlink, tags):
        self.lidarr = Lidarr(tmp_path, hardlink=hardlink)
        self.db, self.root = str(tmp_path / "musefs.db"), tmp_path
        self.hardlink, self.tags = hardlink, tags
        # What the store is to have: the path of each row, and its text tags and pictures,
        # or None where they are what Lidarr has for the file.
        self.rows = {}
        self.unmarked = set()  # the paths of rows that the plugin no longer owns
        # The rows of the files before a damaged one, by album and track.
        self.left = {}
        self.count = 0
        self.had = {}  # what Lidarr had last for each path

    def sync(self, argv=(), **event):
        env = {
            "MUSEFS_DB": self.db,
            "MUSEFS_BIN": str(_musefs_bin()),
            "MUSEFS_LIDARR_URL": "http://lidarr.local",
            "MUSEFS_LIDARR_API_KEY": "secret",
            "MUSEFS_LIDARR_LINK_MODE": "hardlink" if self.hardlink else "symlink",
            "MUSEFS_LIDARR_TAGS": self.tags,
            **event,
        }
        argv = ["--skip-lidarr-preflight", *argv]
        client = Client(self.lidarr, 0)
        client._answer = lambda make: make()
        assert run(argv, env, client_factory=lambda _: client) == 0

    def ids(self, album):
        return {
            "Lidarr_Album_Id": str(album),
            "Lidarr_Album_MBId": self.lidarr.albums[album]["foreignAlbumId"],
            "Lidarr_Artist_Id": str(self.lidarr.albums[album]["artistId"]),
        }

    def paths(self, album):
        return [os.path.realpath(link) for link in self.lidarr.links[album]]

    def taken_over(self, paths):
        """A sync of these files has run: with ``replace`` they have Lidarr's tags."""
        if self.tags == "replace":
            for path in paths:
                if path in self.rows:
                    self.rows[path] = None
                    self.unmarked.discard(path)

    def all(self):
        self.sync(["--all"])
        self.taken_over([path for album in self.lidarr.albums for path in self.paths(album)])

    def download(self, album):
        added = "|".join(map(str, self.lidarr.links[album]))
        ids = self.ids(album)
        self.sync(Lidarr_EventType="AlbumDownload", Lidarr_AddedTrackPaths=added, **ids)

    def upgrade(self, album, damaged=()):
        """``damaged`` has which of the new files are."""
        if damaged and self.hardlink:
            return  # the row is of the path, and it is the damaged file that is there now
        olds = self.paths(album)
        numbers = iter(range(len(olds)))

        def make():
            return b"RF64" + bytes(200) if next(numbers) in damaged else FLAC + os.urandom(64)

        self.lidarr.upgrade(album, make)
        self.download(album)
        for track in damaged:  # nothing in the mount plays the new file, so the old row stays
            self.left.setdefault((album, track), []).append(olds[track])
        self.replaced(album, olds, self.paths(album), but=damaged)

    def upgrade_with_an_edit_in_it(self, album, monkeypatch):
        """Another tool gets to a new row after the scan that made it, and before the sync."""
        olds = self.paths(album)
        if self.hardlink or any(
            self.rows.get(old) is not None or (album, track) in self.left
            for track, old in enumerate(olds)
        ):
            return  # there is no new row, or one that others wait to give their tags to
        sync_records = sync_module.sync_records
        mine = {}

        def edit_first(**kwargs):
            path = self.paths(album)[0]
            self.edit(path, keeps_marker=True)
            mine[path] = self.rows[path]
            return sync_records(**kwargs)

        with monkeypatch.context() as patch:
            patch.setattr(sync_module, "sync_records", edit_first)
            self.upgrade(album)
        if self.tags == "keep":
            self.rows.update(mine)
            self.unmarked.update(mine)

    def replaced(self, album, olds, news, but=()):
        for track, (old, new) in enumerate(zip(olds, news)):
            if old == new or track in but:
                continue
            tags = None
            for path in [*self.left.pop((album, track), []), old]:
                if path in self.rows and path not in self.unmarked:
                    tags = self.rows.pop(path) or tags
            self.rows[new] = tags
        self.taken_over(news)

    def rename(self, album):
        olds = self.paths(album)
        before = self.lidarr.rename(album)
        news = self.paths(album)
        paths = {
            "Lidarr_TrackFile_Paths": "|".join(map(str, self.lidarr.links[album])),
            "Lidarr_TrackFile_PreviousPaths": "|".join(map(str, before)),
        }
        self.sync(Lidarr_EventType="Rename", **paths, **self.ids(album))
        for old, new in zip(olds, news):
            if old in self.rows:
                self.rows[new] = self.rows.pop(old)
                if old in self.unmarked:
                    self.unmarked.discard(old)
                    self.unmarked.add(new)
        self.taken_over(news)

    def delete(self, album, *, files):
        event, paths = self.ids(album), self.paths(album)
        if files:
            self.lidarr.delete(album)
        else:
            del self.lidarr.albums[album]
            rest = self.lidarr.files.items()
            self.lidarr.files = {k: v for k, v in rest if v["albumId"] != album}
        self.deleted(event, files)
        for track, path in enumerate(paths):
            for old in [*self.left.pop((album, track), []), path]:
                if files and old not in self.unmarked:
                    self.rows.pop(old, None)

    def deleted(self, event, files):
        files = str(files)
        self.sync(Lidarr_EventType="AlbumDeleted", Lidarr_Artist_DeletedFiles=files, **event)

    def add_again(self, album):
        """Deleted, added and imported, and only then does the delete's sync run."""
        event, olds = self.ids(album), self.paths(album)
        again = self.lidarr.add_again(album, self.lidarr.delete(album))
        for track in range(len(olds)):
            if (album, track) in self.left:
                self.left[again, track] = self.left.pop((album, track))
        self.download(again)
        self.replaced(again, olds, self.paths(again))
        self.check()
        self.deleted(event, True)

    def describe_picture(self, path):
        """Only what the row says of it. The bytes stay Lidarr's, and so does the marker."""
        self.count += 1
        column = ["mime", "width", "height", "depth", "colors"][self.count % 5]
        conn = connect(self.db)
        try:
            track_id = track_id_for_path(conn, path)
            conn.execute(
                f"UPDATE track_art SET {column} = ? WHERE track_id = ?",
                (f"image/{self.count}" if column == "mime" else self.count, track_id),
            )
            conn.commit()
            self.rows[path] = self._tags(conn, track_id)
        finally:
            conn.close()

    def edit_picture(self, path):
        """Only that, in a row that loses the marker, and still has all of Lidarr's tags."""
        self.count += 1
        conn = connect(self.db)
        try:
            track_id = track_id_for_path(conn, path)
            conn.execute(
                "DELETE FROM tags WHERE track_id = ? AND key = ?", (track_id, MANAGED_KEY)
            )
            self._picture(conn, track_id)
            conn.commit()
            self.unmarked.add(path)
            self.rows[path] = self._tags(conn, track_id)
        finally:
            conn.close()

    def _picture(self, conn, track_id):
        art = upsert_art(conn, f"picked by hand {self.count}".encode())
        replace_track_art(conn, track_id, [(art, 3, "", "image/png")])

    def edit(self, path, *, keeps_marker):
        self.count += 1
        conn = connect(self.db)
        try:
            track_id = track_id_for_path(conn, path)
            pairs = [("title", f"Mine {self.count}"), ("mood", "calm")]
            if path not in self.unmarked and not keeps_marker:
                pairs.append(("musicbrainz_releasegroupid", "group-1"))
            if keeps_marker:
                merge_tags(conn, track_id, pairs, ["date"])
            else:
                replace_tags(conn, track_id, pairs)
                self.unmarked.add(path)
            if self.count % 2:
                self._picture(conn, track_id)
            conn.commit()
            self.rows[path] = self._tags(conn, track_id)
        finally:
            conn.close()

    @staticmethod
    def _tags(conn, track_id):
        tags = sorted(
            (tag.key, tag.value)
            for tag in tags_for_track(conn, track_id)
            if tag.value_blob is None and tag.key != MANAGED_KEY
        )
        pictures = conn.execute(
            "SELECT data, mime, width, height, depth, colors FROM track_art "
            "JOIN art ON art.id = art_id WHERE track_id = ?",
            (track_id,),
        )
        return tags, [(bytes(data), *about) for data, *about in pictures]

    def check(self):
        conn = connect(self.db)
        try:
            stored = {
                path_value(path): self._tags(conn, track_id)
                for track_id, path in conn.execute("SELECT id, backing_path FROM tracks")
            }
        finally:
            conn.close()
        now = self.lidarr.expected()
        for path, (tags, pictures) in list(stored.items()):
            if path in self.rows and self.rows[path] is None:
                tags = dict(tags)
                group = tags["musicbrainz_releasegroupid"].rpartition("-")[2]
                cover = f"the picture at /cover/{group}".encode()
                if pictures != [(cover, "application/octet-stream", None, None, 0, 0)]:
                    continue
                have = (tags["artist"], tags["title"], tags["musicbrainz_albumid"])
                if now.get(path, self.had.get(path)) == have:
                    stored[path] = None
        self.had.update(now)
        assert stored == self.rows


@pytest.mark.parametrize("tags", ["keep", "replace"])
@pytest.mark.parametrize("hardlink", [False, True], ids=["symlink", "hardlink"])
@pytest.mark.parametrize("seed", SEEDS)
def test_what_another_tool_wrote_is_kept(seed, hardlink, tags, tmp_path, monkeypatch):
    rng = random.Random(seed)
    world = World(tmp_path, hardlink, tags)
    # A file of an album that Lidarr has too, which the plugin never wrote.
    own = tmp_path / "own.flac"
    own.write_bytes(FLAC + os.urandom(64))
    run_scan(str(_musefs_bin()), world.db, own)
    world.rows[str(own)] = [], []
    world.edit(str(own), keeps_marker=False)
    for album in world.lidarr.albums:
        world.rows.update(dict.fromkeys(world.paths(album)))
    world.all()
    world.check()
    done = []
    for _ in range(STEPS):
        what = rng.choice(
            ["edit"] * 4
            + ["upgrade"] * 3
            + ["damaged"] * 2
            + ["edit in a sync", "picture", "description", "rename", "all", "delete"]
        )
        album = rng.choice(sorted(world.lidarr.albums))
        done.append((what, album))
        if what == "upgrade":
            world.upgrade(album)
        elif what == "damaged":
            damaged = rng.choice([(0,), (1,), (0, 1)])
            done.append(damaged)
            world.upgrade(album, damaged)
        elif what == "edit in a sync":
            world.upgrade_with_an_edit_in_it(album, monkeypatch)
        elif what in ("picture", "description"):
            paths = [p for p in world.paths(album) if world.rows.get(p, 0) is None]
            if paths:
                edit = world.edit_picture if what == "picture" else world.describe_picture
                edit(paths[0])
        elif what == "rename":
            world.rename(album)
        elif what == "all":
            world.all()
        elif what == "edit":
            path = rng.choice([p for p in world.paths(album) if p in world.rows] or [str(own)])
            keeps = path not in world.unmarked and rng.random() < 0.7
            done.append((path, keeps))
            world.edit(path, keeps_marker=keeps)
        elif rng.random() < 0.3:
            world.add_again(album)
        elif len(world.lidarr.albums) > 3:
            world.delete(album, files=rng.random() < 0.5)
        try:
            world.check()
        except AssertionError:
            print(*done, sep="\n")
            raise
