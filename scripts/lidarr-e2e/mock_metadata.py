"""Mock of Lidarr's metadata server (api.lidarr.audio) for the e2e gate.

Replays captured Komiku artist/album resources so a real Lidarr can add and
monitor the artist with no network dependency. Lidarr is pointed here via its
`metadatasource` Config key; it appends routes like `artist/{mbid}` and
`album/{mbid}` to the configured base (see Lidarr's MetadataRequestBuilder).
"""

from __future__ import annotations

import argparse
import base64
import json
import os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlparse

FIXTURES_DIR = os.path.join(os.path.dirname(__file__), "fixtures", "metadata")

# A minimal valid 1x1 PNG. album.json's cover image Url points back here so the
# real Lidarr downloads it locally (network-free), then musefs-lidarr-sync writes
# it into the store as the served file's cover art.
COVER_PNG = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg=="
)


def _load(name, port):
    with open(os.path.join(FIXTURES_DIR, name)) as fh:
        # The fixtures have the cover at the default port of this mock.
        return json.loads(fh.read().replace(":9701/", f":{port}/"))


# Not in the fixture, since Lidarr refuses a download that lacks a track of the album.
SECOND_TRACK = {
    "Id": "11111111-2222-4333-8444-555555555555",
    "RecordingId": "11111111-2222-4333-8444-666666666666",
    "TrackName": "The answer",
    "TrackNumber": "2",
    "TrackPosition": 2,
}


def _with_second_track(album):
    release = album["Releases"][0]
    tracks = [*release["Tracks"], {**release["Tracks"][0], **SECOND_TRACK}]
    return {**album, "Releases": [{**release, "TrackCount": len(tracks), "Tracks": tracks}]}


def make_handler(port, two_tracks_while):
    artist = _load("artist.json", port)
    album = _load("album.json", port)

    class Handler(BaseHTTPRequestHandler):
        # Lidarr's MediaCoverService issues a HEAD before downloading cover art;
        # an unhandled HEAD returns 501, so the cover never downloads. do_HEAD
        # replays do_GET's routing/headers with the body suppressed.
        _head = False

        def _send(self, obj, code=200):
            body = json.dumps(obj).encode()
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            if not self._head:
                self.wfile.write(body)

        def _send_bytes(self, data, ctype):
            self.send_response(200)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            if not self._head:
                self.wfile.write(data)

        def do_HEAD(self):  # noqa: N802
            self._head = True
            try:
                self.do_GET()
            finally:
                self._head = False

        def do_GET(self):  # noqa: N802
            path = urlparse(self.path).path
            # strip the /api/v0.4 prefix Lidarr's base URL carries
            route = path.split("/api/v0.4/", 1)[-1] if "/api/v0.4/" in path else path.lstrip("/")
            if route == "cover.jpg":
                self._send_bytes(COVER_PNG, "image/png")
            elif route.startswith("artist/"):
                self._send(artist)
            elif route.startswith("album/"):
                two = two_tracks_while and os.path.exists(two_tracks_while)
                self._send(_with_second_track(album) if two else album)
            elif route.startswith("recent/"):
                self._send({"Items": [], "Limited": False})
            elif route.startswith("search"):
                self._send([artist])
            else:
                self._send({"error": f"unmocked route: {route}"}, code=404)

        def log_message(self, *args):  # quiet
            pass

    return Handler


def main(argv=None):
    p = argparse.ArgumentParser()
    p.add_argument("--port", type=int, required=True)
    p.add_argument("--two-tracks-while", help="add a track while this file exists")
    a = p.parse_args(argv)
    ThreadingHTTPServer(
        ("0.0.0.0", a.port), make_handler(a.port, a.two_tracks_while)
    ).serve_forever()


if __name__ == "__main__":  # pragma: no cover
    main()
