"""Syncs that overlap leave the store as Lidarr has it now (#868, #869).

A Lidarr that upgrades, renames and deletes albums, and starts a sync for each without
waiting for the one before, answers slowly and now and then has an ``--all`` running
beside them. Once all are done, each file has the tags of its own release, and no row is
left of a file that Lidarr no longer has. With the real ``musefs``.
``MUSEFS_OVERLAP_SEED`` has the seeds to run, with spaces between."""

from __future__ import annotations

import copy
import os
import random
import threading
import time

import pytest
from musefs_common import connect, path_value, tags_for_track, track_ids_by_tag
from test_path_gate import _musefs_bin

from musefs_lidarr.cli_sync import run
from musefs_lidarr.errors import LidarrApiError
from musefs_lidarr.mapping import MANAGED_KEY, MANAGED_VALUE

pytestmark = pytest.mark.musefs_bin

SEEDS = [int(s) for s in os.environ.get("MUSEFS_OVERLAP_SEED", "0 1 2 3 4 5 6 7").split()]
FLAC = (
    b"fLaC\x80\x00\x00\x22"
    + bytes.fromhex("10001000000000000000" + "0ac442f000000000")
    + bytes(16)
)
TRACKS = 2


class Lidarr:
    """What Lidarr knows and has on disk. ``state`` is taken for one answer or one change
    at a time, so a sync that asks twice can get answers from before and after a change."""

    def __init__(self, tmp_path, *, hardlink=False):
        self.root = tmp_path
        self.place = os.link if hardlink else os.symlink
        self.state = threading.Lock()
        self.artists = {n: {"id": n, "artistName": f"Artist {n}"} for n in (1, 2, 3)}
        for n, artist in self.artists.items():
            artist["foreignArtistId"] = f"artist-{n}"
        self.albums, self.files, self.links = {}, {}, {}
        self.next_id = 100
        for album in range(1, 7):
            self.albums[album] = {
                "id": album,
                "artistId": 1 + album % 3,
                "title": f"Album {album}",
                "foreignAlbumId": f"group-{album}",
                "images": [{"coverType": "cover", "url": f"/cover/{album}"}],
            }
            self.links[album] = [
                tmp_path / "library" / f"{album}" / f"{track}.flac" for track in range(TRACKS)
            ]
            self.upgrade(album)

    def upgrade(self, album, make=lambda: FLAC + os.urandom(64)):
        """Other files take the place of the ones there, and leave those where they are."""
        self.next_id += 1
        release = self.next_id
        downloads = self.root / "downloads" / f"{album}-{release}"
        downloads.mkdir(parents=True)
        self.albums[album]["releases"] = [
            {"foreignReleaseId": f"release-{release}", "monitored": True}
        ]
        self.files = {k: v for k, v in self.files.items() if v["albumId"] != album}
        for track, link in enumerate(self.links[album]):
            file = downloads / f"{track}.flac"
            file.write_bytes(make())
            link.parent.mkdir(parents=True, exist_ok=True)
            link.unlink(missing_ok=True)
            self.place(file, link)
            self.next_id += 1
            self.files[self.next_id] = {
                "id": self.next_id,
                "path": str(link),
                "albumId": album,
                "artistId": self.albums[album]["artistId"],
                "release": release,
                "track": track,
            }

    def rename(self, album):
        self.next_id += 1
        before = list(self.links[album])
        after = [link.with_name(f"{n}-{self.next_id}.flac") for n, link in enumerate(before)]
        for old, new in zip(before, after):
            old.rename(new)
        self.links[album] = after
        for file in self.files.values():
            if file["albumId"] == album:
                file["path"] = str(after[file["track"]])
        return before

    def delete(self, album):
        for link in self.links[album]:
            link.unlink()
        self.files = {k: v for k, v in self.files.items() if v["albumId"] != album}
        return self.albums.pop(album)

    def add_again(self, album, was):
        """As another album to Lidarr, with an id of its own, and the same to MusicBrainz."""
        self.next_id += 1
        again = self.next_id
        self.albums[again] = {**was, "id": again}
        self.links[again] = self.links.pop(album)
        self.upgrade(again)
        return again

    def retitle(self, artist):
        """Another name for an artist, which each of the artist's files has."""
        self.next_id += 1
        self.artists[artist]["artistName"] = f"Artist {artist} as {self.next_id}"
        return [file["path"] for file in self.files.values() if file["artistId"] == artist]

    def expected(self):
        return {
            os.path.realpath(file["path"]): (
                self.artists[file["artistId"]]["artistName"],
                f"{file['albumId']}/{file['track']} of {file['release']}",
                f"release-{file['release']}",
            )
            for file in self.files.values()
        }


class Client:
    def __init__(self, lidarr, seed):
        self.lidarr, self.rng = lidarr, random.Random(seed)

    def _answer(self, make):
        time.sleep(self.rng.choice([0, 0, 0.002, 0.03]))
        with self.lidarr.state:
            answer = copy.deepcopy(make())
        time.sleep(self.rng.choice([0, 0, 0.002, 0.03]))
        return answer

    def _mbid(self, file):
        return self.lidarr.albums[file["albumId"]]["foreignAlbumId"]

    def files_now(self, *, album_mbid=None, artist_mbid=None):
        def files():
            artists = {
                artist["id"]
                for artist in self.lidarr.artists.values()
                if artist["foreignArtistId"] == artist_mbid
            }
            albums = {
                album["id"]
                for album in self.lidarr.albums.values()
                if album["foreignAlbumId"] == album_mbid or album["artistId"] in artists
            }
            return [file for file in self.lidarr.files.values() if file["albumId"] in albums]

        return self._answer(files)

    def _files(self, artist_id, album_id):
        return [
            file
            for file in self.lidarr.files.values()
            if artist_id in (None, file["artistId"]) and album_id in (None, file["albumId"])
        ]

    def artists(self):
        return self._answer(lambda: list(self.lidarr.artists.values()))

    def artist(self, artist_id):
        return self._answer(lambda: self.lidarr.artists[artist_id])

    def album(self, album_id):
        album = self._answer(lambda: self.lidarr.albums.get(album_id))
        if album is None:
            raise LidarrApiError("Lidarr API request failed with HTTP 404", status=404)
        return album

    def track_files(self, *, artist_id=None, album_id=None):
        return self._answer(lambda: self._files(artist_id, album_id))

    def media_cover(self, url):
        return f"the picture at {url}".encode()

    def _ids(self, file):
        """Every other album stays the same release for good, and has one recording on all
        its tracks. The others are another release after each upgrade."""
        mbid, track = self._mbid(file), file["track"]
        if int(mbid.rpartition("-")[2]) % 2:
            return f"recording-{mbid}-{track}", f"track-{file['release']}-{track}"
        return f"recording-{mbid}", f"track-{mbid}-{track}"

    def tracks(self, *, artist_id=None, album_id=None):
        return self._answer(
            lambda: [
                {
                    "trackFileId": file["id"],
                    "title": f"{file['albumId']}/{file['track']} of {file['release']}",
                    "albumId": file["albumId"],
                    "foreignRecordingId": self._ids(file)[0],
                    "foreignTrackId": self._ids(file)[1],
                }
                for file in self._files(artist_id, album_id)
            ]
        )


PREFLIGHT = "--skip-lidarr-preflight"


@pytest.mark.parametrize("seed", SEEDS)
def test_the_store_ends_as_lidarr_has_it(seed, tmp_path, capsys):
    rng = random.Random(seed)
    lidarr = Lidarr(tmp_path)
    db = str(tmp_path / "musefs.db")
    raised, threads = [], []

    def start(argv=(), **event):
        env = {
            "MUSEFS_DB": db,
            "MUSEFS_BIN": str(_musefs_bin()),
            "MUSEFS_LIDARR_URL": "http://lidarr.local",
            "MUSEFS_LIDARR_API_KEY": "secret",
            **event,
        }
        client = Client(lidarr, rng.random())

        def sync():
            try:
                code = run([PREFLIGHT, *argv], env, client_factory=lambda _: client)
                # The album can be deleted while its own sync waits. Lidarr answers 404 then,
                # as it does if its address is wrong, and that is no success.
                album = event.get("Lidarr_Album_Id")
                assert code == 0 or (album and int(album) not in lidarr.albums), event or argv
            except Exception as exc:  # noqa: BLE001
                raised.append(exc)

        threads.append(threading.Thread(target=sync))
        threads[-1].start()

    start(["--all"])
    threads[0].join()
    steps = ["upgrade"] * 6 + ["rename", "retitle", "all"] * 2 + ["delete", "add again"]
    # The last two so that nothing makes up for an `--all` that wrote what it was told before.
    for what in [*rng.choices(steps, k=13), "all", "retitle"]:
        album = rng.choice(sorted(lidarr.albums))
        ids = {
            "Lidarr_Album_Id": str(album),
            "Lidarr_Album_MBId": lidarr.albums[album]["foreignAlbumId"],
            "Lidarr_Artist_Id": str(lidarr.albums[album]["artistId"]),
        }
        if what == "all":
            start(["--all"])
        elif what == "upgrade":
            with lidarr.state:
                lidarr.upgrade(album)
            added = "|".join(map(str, lidarr.links[album]))
            start(Lidarr_EventType="AlbumDownload", Lidarr_AddedTrackPaths=added, **ids)
        elif what == "rename":
            with lidarr.state:
                before = lidarr.rename(album)
            paths = {
                "Lidarr_TrackFile_Paths": "|".join(map(str, lidarr.links[album])),
                "Lidarr_TrackFile_PreviousPaths": "|".join(map(str, before)),
            }
            start(Lidarr_EventType="Rename", **paths, **ids)
        elif what == "retitle":
            artist = rng.choice(sorted(lidarr.artists))
            with lidarr.state:
                paths = "|".join(lidarr.retitle(artist))
            ids = {"Lidarr_Artist_Id": str(artist), "Lidarr_TrackFile_Paths": paths}
            start(Lidarr_EventType="Rename", **ids)
        elif what == "add again" or len(lidarr.albums) > 3:
            with lidarr.state:
                was = lidarr.delete(album)
            start(Lidarr_EventType="AlbumDeleted", Lidarr_Artist_DeletedFiles="True", **ids)
            if what == "add again":
                with lidarr.state:
                    again = lidarr.add_again(album, was)
                ids["Lidarr_Album_Id"] = str(again)
                added = "|".join(map(str, lidarr.links[again]))
                start(Lidarr_EventType="AlbumDownload", Lidarr_AddedTrackPaths=added, **ids)
        time.sleep(rng.choice([0, 0.01, 0.05, 0.15]))
    for thread in threads:
        thread.join()

    conn = connect(db)
    try:
        stored = {}
        for track_id in track_ids_by_tag(conn, MANAGED_KEY, MANAGED_VALUE):
            query = "SELECT backing_path FROM tracks WHERE id = ?"
            path = path_value(conn.execute(query, (track_id,)).fetchone()[0])
            tags = {tag.key: tag.value for tag in tags_for_track(conn, track_id)}
            stored[path] = (tags["artist"], tags["title"], tags["musicbrainz_albumid"])
    finally:
        conn.close()
    assert stored == lidarr.expected(), capsys.readouterr().err
    assert raised == []
