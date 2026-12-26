"""What people are told to run takes as many times as long on as many times the files, and
the sync of one album as long as ever (#861). With the real ``musefs``."""

from __future__ import annotations

import time
from collections import defaultdict

import pytest
from musefs_common import connect, track_ids_by_tag
from test_overlap import FLAC
from test_path_gate import _musefs_bin

from musefs_lidarr.cli_sync import run
from musefs_lidarr.mapping import MANAGED_KEY, MANAGED_VALUE

pytestmark = pytest.mark.musefs_bin

FEW, TIMES, LEEWAY = 400, 8, 3
# What takes less than this on the smaller library counts as this.
LEAST = 0.2


class Client:
    """Albums of ten. One in four is by one artist, the others by one for each four."""

    def __init__(self, root, files):
        self.albums, self.files, self.titles = {}, defaultdict(list), defaultdict(list)
        self.by_artist = defaultdict(list)
        for n in range(files):
            album = 1 + n // 10
            artist = 1 if album % 4 == 0 else 2 + album // 4
            if album not in self.albums:
                self.by_artist[artist].append(album)
                self.albums[album] = {
                    "id": album,
                    "artistId": artist,
                    "title": f"Album {album}",
                    "foreignAlbumId": f"group-{album}",
                    "releases": [{"foreignReleaseId": f"release-{album}", "monitored": True}],
                }
            path = root / "library" / f"{artist}" / f"{album}" / f"{n}.flac"
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(FLAC + n.to_bytes(8, "big") * 8)
            ids = {"albumId": album, "artistId": artist}
            self.files[album].append({"id": n + 1, "path": str(path), **ids})
            self.titles[album].append({"trackFileId": n + 1, "title": f"Song {n}", **ids})

    def _of(self, what, artist_id, album_id):
        albums = [album_id] if album_id is not None else self.by_artist[artist_id]
        return [one for album in albums for one in what[album]]

    def track_files(self, *, artist_id=None, album_id=None):
        return self._of(self.files, artist_id, album_id)

    def tracks(self, *, artist_id=None, album_id=None):
        return self._of(self.titles, artist_id, album_id)

    def artists(self):
        return [self.artist(n) for n in self.by_artist]

    def artist(self, artist_id):
        return {
            "id": artist_id,
            "artistName": f"Artist {artist_id}",
            "foreignArtistId": f"artist-{artist_id}",
        }

    def album(self, album_id):
        return self.albums[album_id]

    def files_now(self, *, album_mbid=None, artist_mbid=None):
        gone = [a for a, album in self.albums.items() if album["foreignAlbumId"] == album_mbid]
        return [file for album in gone for file in self.files[album]]


def _times(root, files):
    client = Client(root, files)
    db = root / "musefs.db"
    times = {}

    def step(what, *argv, **event):
        env = {
            "MUSEFS_DB": str(db),
            "MUSEFS_BIN": str(_musefs_bin()),
            "MUSEFS_LIDARR_URL": "http://lidarr.local",
            "MUSEFS_LIDARR_API_KEY": "secret",
            **event,
        }
        start = time.monotonic()
        argv = ["--skip-lidarr-preflight", *argv]
        assert run(argv, env, client_factory=lambda _: client) == 0
        times[what] = time.monotonic() - start

    def stored():
        conn = connect(str(db))
        try:
            return len(track_ids_by_tag(conn, MANAGED_KEY, MANAGED_VALUE))
        finally:
            conn.close()

    step("--all", "--all")
    assert stored() == files
    step("--all again", "--all")
    ids = {"Lidarr_Album_Id": "1", "Lidarr_Album_MBId": "group-1", "Lidarr_Artist_Id": "2"}
    added = "|".join(file["path"] for file in client.files[1])
    step("one album", Lidarr_EventType="AlbumDownload", Lidarr_AddedTrackPaths=added, **ids)
    client.files[1].clear()
    step(
        "delete an album",
        Lidarr_EventType="AlbumDeleted",
        Lidarr_Artist_DeletedFiles="True",
        **ids,
    )
    assert stored() == files - 10
    return times


def test_no_sync_takes_out_of_proportion_long_on_a_larger_library(tmp_path, capsys):
    few = _times(tmp_path / "few", FEW)
    many = _times(tmp_path / "many", FEW * TIMES)
    report = {what: (round(took, 2), round(many[what], 2)) for what, took in few.items()}
    with capsys.disabled():
        print(f"\n{FEW} and {FEW * TIMES} files: {report}")
    slow = {
        what
        for what, took in few.items()
        if many[what] > max(took, LEAST) * LEEWAY * (TIMES if what.startswith("--all") else 1)
    }
    assert not slow, report
