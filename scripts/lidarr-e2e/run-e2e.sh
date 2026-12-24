#!/usr/bin/env bash
# Full real-instance Lidarr e2e (issue #224, the download-client OnReleaseImport
# gap). Boots a real Lidarr against three local mocks (metadata/indexer/qbit),
# drives a genuine grab -> download-complete -> import of a real CC0 album as a
# NewDownload, and lets Lidarr exec the REAL musefs scripts:
#   * import script  (musefs-lidarr-import) symlinks the library entry to the
#     untouched backing download, and
#   * OnReleaseImport (musefs-lidarr-sync) writes Lidarr's metadata into the
#     musefs store.
# Then it serves the store through the real musefs binary and proves the served
# file carries Lidarr's tags (overriding the backing file's deliberately-wrong
# artist) with the backing audio bytes unchanged.
#
# Deterministic and network-free (the metadata server is mocked too). Needs
# docker/podman + /dev/fuse + ffmpeg/ffprobe + fuse3 + a built musefs binary.
#
# It then replaces the file with an upgrade, and the mount must show the track
# once, with the new audio. LINK_MODE=hardlink runs the other link mode, and goes
# on to delete the finished download, which the mount must keep serving.
#
# Usage: [LINK_MODE=symlink|hardlink] scripts/lidarr-e2e/run-e2e.sh /path/to/musefs
set -uo pipefail
MUSEFS="${1:?usage: run-e2e.sh /path/to/musefs}"
: "${DOCKER:=docker}"
: "${LIDARR_HOST_PORT:=8686}"
: "${LINK_MODE:=symlink}"
: "${LIDARR_IMAGE:?set LIDARR_IMAGE to a pinned linuxserver/lidarr@sha256:... digest}"
HERE="$(cd "$(dirname "$0")" && pwd)"; REPO="$(cd "$HERE/../.." && pwd)"
KEY="musefse2e000000000000000000000000"; MBID=fca800c1-6fc3-4bfb-a5de-8c2398c27bc0
BTIH=0123456789abcdef0123456789abcdef01234567
B="http://localhost:${LIDARR_HOST_PORT}/api/v1"; HC=host.containers.internal
ART_ID=1
W="$(mktemp -d)"; CID=lidarr-e2e-$$; M1=""; M2=""; M3=""
cleanup(){ for p in $M1 $M2 $M3; do kill "$p" 2>/dev/null||true; done
  [ -n "${MOUNT_PID:-}" ] && kill "$MOUNT_PID" 2>/dev/null||true; fusermount3 -u "$W/mnt" 2>/dev/null||true
  "$DOCKER" rm -f "$CID" >/dev/null 2>&1||true; reown "$W"; rm -rf "$W"; }
trap cleanup EXIT
fail(){ echo "FAIL: $*" >&2; exit 1; }
# Rootful Docker writes bind-mounted files as real root; chown them back to the
# runner so the host can edit/read/delete them. No-op under rootless podman
# (already mapped to the host user) and where passwordless sudo is unavailable.
reown(){ sudo -n chown -R "$(id -u):$(id -g)" "$@" 2>/dev/null || true; }
api(){ curl -sS -H "X-Api-Key: $KEY" -H "Content-Type: application/json" "$@"; }
jq1(){ python3 -c "import json,sys;d=json.load(sys.stdin);print($1)"; }

DL="$W/downloads/Komiku"; LIB="$W/library"; mkdir -p "$DL" "$LIB" "$W/config" "$W/store" "$W/bin" "$W/mnt"
# Staged "download": the vendored CC0 clip, tagged with the real MBIDs + title so
# Lidarr matches and imports it — but deliberately WITHOUT albumartist or date.
# Those are fields Lidarr's metadata supplies, so finding them on the *served*
# file proves musefs-lidarr-sync applied Lidarr's metadata (not the file's tags).
ffmpeg -hide_banner -loglevel error -y -i "$HERE/fixtures/komiku-the-calling.flac" -c copy \
  -metadata ARTIST=Komiku -metadata ALBUM="The adventure goes on, vol.1" \
  -metadata TITLE="The calling" -metadata track=1 \
  -metadata MUSICBRAINZ_ARTISTID=$MBID -metadata MUSICBRAINZ_ALBUMID=59d2fc91-8a6a-45da-9e12-51b01d2a50d7 \
  -metadata MUSICBRAINZ_RELEASETRACKID=7fe0e7ac-d373-4c34-9a47-f4582ed345ef \
  -metadata MUSICBRAINZ_TRACKID=c6c102b4-755a-4fff-ab96-f2bbd6d39deb \
  "$DL/01 - The calling.flac" || fail "ffmpeg tag"
BACKING="$DL/01 - The calling.flac"
SHA_BEFORE="$(sha256sum "$BACKING" | awk '{print $1}')" || fail "sha256 of backing file"
[ -n "$SHA_BEFORE" ] || fail "empty sha256 for backing file"

# wrappers + env into the bind dir
cp "$HERE/import_wrapper.sh" "$HERE/sync_wrapper.sh" "$W/bin/"; chmod +x "$W/bin/"*.sh
printf 'export MUSEFS_LIDARR_API_KEY=%s\nexport MUSEFS_LIDARR_LINK_MODE=%s\n' "$KEY" "$LINK_MODE" > "$W/bin/env.sh"

# The sync runs the binary itself. It is linked against the host's glibc and the
# container is musl, so it goes in with its loader and libraries.
mkdir "$W/bin/lib"; cp "$MUSEFS" "$W/bin/lib/musefs"
for l in $(ldd "$MUSEFS" | grep -o '/[^ ]*'); do cp -L "$l" "$W/bin/lib/"; done
LOADER="$(basename "$(ldd "$MUSEFS" | grep -o '/[^ ]*ld-linux[^ ]*' | head -n1)")"
[ -n "$LOADER" ] || fail "no glibc loader in ldd $MUSEFS"
printf '#!/bin/sh\nexec /musefs/bin/lib/%s --library-path /musefs/bin/lib /musefs/bin/lib/musefs "$@"\n' "$LOADER" > "$W/bin/musefs"
chmod +x "$W/bin/musefs"

# One mount holds the downloads and the library: a hard link cannot cross two.
echo "=== mocks ==="
python3 "$HERE/mock_metadata.py" --port 9701 >/tmp/m1.log 2>&1 & M1=$!
python3 "$HERE/mock_indexer.py"  --port 9702 >/tmp/m2.log 2>&1 & M2=$!
python3 "$HERE/mock_qbit.py" --port 9703 --hash $BTIH --category music --save-path "$W/downloads" --content-path "$DL" >/tmp/m3.log 2>&1 & M3=$!
sleep 1

echo "=== boot Lidarr ==="
"$DOCKER" run -d --name "$CID" -e PUID=0 -e PGID=0 -e TZ=UTC -e LIDARR__AUTH__APIKEY="$KEY" \
  --add-host=host.containers.internal:host-gateway \
  -p "${LIDARR_HOST_PORT}:8686" -v "$W/config":/config \
  -v "$W":"$W" -v "$W/store":/musefs/store -v "$W/bin":/musefs/bin \
  -v "$REPO/contrib/lidarr/src":/musefs/lidarr-src:ro -v "$REPO/contrib/python-musefs/src":/musefs/common-src:ro \
  "$LIDARR_IMAGE" >/dev/null || fail "docker run"
for _ in $(seq 1 90); do curl -fsS -H "X-Api-Key: $KEY" "$B/system/status" >/dev/null 2>&1 && break; sleep 2; done
"$DOCKER" exec --user 0 "$CID" apk add --no-cache python3 >/dev/null 2>&1 || fail "apk python3"
DB=$(find "$W/config" -name lidarr.db|head -1)
"$DOCKER" stop -t 20 "$CID" >/dev/null
reown "$W/config"   # lidarr.db is root-owned under rootful Docker; make it host-writable
python3 -c "import sqlite3;c=sqlite3.connect('$DB');c.execute(\"INSERT OR REPLACE INTO Config (Key,Value) VALUES ('metadatasource',?)\",('http://$HC:9701/api/v0.4',));c.commit();c.close()" || fail "metadatasource"
"$DOCKER" start "$CID" >/dev/null
for _ in $(seq 1 90); do curl -fsS -H "X-Api-Key: $KEY" "$B/system/status" >/dev/null 2>&1 && break; sleep 2; done

echo "=== configure ==="
api -X POST "$B/rootfolder" -d "{\"name\":\"library\",\"path\":\"$LIB\",\"defaultQualityProfileId\":1,\"defaultMetadataProfileId\":1}" >/dev/null
MM=$(api "$B/config/mediamanagement"|jq1 "json.dumps({**d,'allowFingerprinting':'never','useScriptImport':True,'scriptImportPath':'/musefs/bin/import_wrapper.sh'})")
api -X PUT "$B/config/mediamanagement" -d "$MM" >/dev/null
api -X POST "$B/downloadclient?forceSave=true" -d "{\"enable\":true,\"protocol\":\"torrent\",\"priority\":1,\"name\":\"qb\",\"implementation\":\"QBittorrent\",\"configContract\":\"QBittorrentSettings\",\"fields\":[{\"name\":\"host\",\"value\":\"$HC\"},{\"name\":\"port\",\"value\":9703},{\"name\":\"useSsl\",\"value\":false},{\"name\":\"username\",\"value\":\"x\"},{\"name\":\"password\",\"value\":\"x\"},{\"name\":\"musicCategory\",\"value\":\"music\"}]}" >/dev/null
api -X POST "$B/indexer?forceSave=true" -d "{\"enable\":true,\"enableRss\":false,\"enableAutomaticSearch\":true,\"enableInteractiveSearch\":true,\"protocol\":\"torrent\",\"priority\":25,\"name\":\"idx\",\"implementation\":\"Torznab\",\"configContract\":\"TorznabSettings\",\"fields\":[{\"name\":\"baseUrl\",\"value\":\"http://$HC:9702\"},{\"name\":\"apiPath\",\"value\":\"/api\"},{\"name\":\"categories\",\"value\":[3040]},{\"name\":\"minimumSeeders\",\"value\":1}]}" >/dev/null
api -X POST "$B/notification?forceSave=true" -d '{"onReleaseImport":true,"name":"musefs","implementation":"CustomScript","configContract":"CustomScriptSettings","fields":[{"name":"path","value":"/musefs/bin/sync_wrapper.sh"}]}' >/dev/null

echo "=== add Komiku ==="
LK=$(api "$B/artist/lookup?term=lidarr:$MBID")
ADD=$(echo "$LK"|jq1 "json.dumps({**d[0],'rootFolderPath':'$LIB','qualityProfileId':1,'metadataProfileId':1,'monitored':True,'addOptions':{'monitor':'all','searchForMissingAlbums':False}})")
api -X POST "$B/artist" -d "$ADD" >/dev/null
ALBID=""; for _ in $(seq 1 40); do ALBID=$(api "$B/album?artistId=$ART_ID" 2>/dev/null|jq1 "d[0]['id'] if d else ''" 2>/dev/null); [ -n "$ALBID" ] && break; sleep 2; done
[ -n "$ALBID" ] || fail "album not created"

echo "=== search + import ==="
api -X POST "$B/command" -d "{\"name\":\"AlbumSearch\",\"albumIds\":[$ALBID]}" >/dev/null; sleep 10
IMPORTED=""
for _ in $(seq 1 24); do
  api -X POST "$B/command" -d '{"name":"RefreshMonitoredDownloads"}' >/dev/null
  [ -L "$LIB/Komiku/01 - The calling.flac" ] || [ -f "$LIB/Komiku/01 - The calling.flac" ] && { IMPORTED=1; break; }
  sleep 5
done
[ -n "$IMPORTED" ] || { echo "--- lidarr log ---"; "$DOCKER" exec "$CID" sh -c 'tail -n 40 /config/logs/lidarr.txt'|grep -iE 'import|reject|script|sync'|tail -15; fail "import did not complete"; }

# The in-container sync/import (root under rootful Docker) wrote the store +
# library symlinks; chown those back so the host musefs read/mount/assert path
# works. Deliberately NOT $W/downloads: the backing file is host-created and only
# read in-container, so chowning it would bump its ctime after the store recorded
# its freshness stamp — tripping the (size, mtime, ctime) backing-changed guard
# (musefs-core freshness, #276) and failing the serve with an I/O error.
# Hard links share that ctime, so there the library keeps its owner too.
reown "$W/store" "$W/config"
[ "$LINK_MODE" = symlink ] && reown "$LIB"
echo "=== assertions ==="
LIBFILE="$LIB/Komiku/01 - The calling.flac"
if [ "$LINK_MODE" = symlink ]; then
  [ -L "$LIBFILE" ] || fail "library entry is not a symlink (import script didn't run): $(ls -l "$LIBFILE")"
  echo "  [ok] library entry is a symlink -> $(readlink "$LIBFILE")"
else
  { [ ! -L "$LIBFILE" ] && [ "$LIBFILE" -ef "$BACKING" ]; } || fail "library entry is not a hard link to the download: $(ls -li "$LIBFILE" "$BACKING")"
  echo "  [ok] library entry is a hard link to the download"
fi
# store got Lidarr's artist (the sync wrote Lidarr's API metadata)
python3 - "$W/store/store.db" <<'PY' || fail "store does not carry Lidarr artist=Komiku"
import sqlite3,sys
c=sqlite3.connect(sys.argv[1])
vals=[r[0] for r in c.execute("SELECT value FROM tags WHERE key='artist'")]
print("  [ok] store artist tags:", vals)
assert "Komiku" in vals, vals
PY
# store got the album cover (the sync fetched Lidarr's MediaCover art)
python3 - "$W/store/store.db" <<'PY' || fail "store carries no album art"
import sqlite3,sys
c=sqlite3.connect(sys.argv[1])
n=c.execute("SELECT COUNT(*) FROM track_art").fetchone()[0]
print("  [ok] store track_art rows:", n)
assert n>=1, n
PY
SHA_AFTER="$(sha256sum "$BACKING" | awk '{print $1}')"
[ "$SHA_BEFORE" = "$SHA_AFTER" ] || fail "backing audio bytes changed"
echo "  [ok] backing bytes unchanged"
# serve through musefs and prove the served file shows Lidarr's metadata
"$MUSEFS" mount "$W/mnt" --db "$W/store/store.db" & MOUNT_PID=$!
for _ in $(seq 1 30); do mountpoint -q "$W/mnt" && break; sleep 1; done
SERVED="$(find "$W/mnt" -name '*.flac' | head -n1)"; [ -n "$SERVED" ] || fail "no served file"
# the backing file must NOT carry the fields we attribute to Lidarr
ffprobe -hide_banner -loglevel error -show_format -of json "$BACKING" > "$W/backing.json"
python3 - "$W/backing.json" <<'PY' || fail "backing file unexpectedly already had albumartist/date"
import json,sys
t={k.lower():v for k,v in json.load(open(sys.argv[1]))["format"].get("tags",{}).items()}
assert not t.get("album_artist") and not t.get("albumartist"), f"backing has albumartist: {t}"
assert not t.get("date"), f"backing has date: {t}"
print("  [ok] backing file has no albumartist/date (so the served ones must be Lidarr's)")
PY
ffprobe -hide_banner -loglevel error -show_format -of json "$SERVED" > "$W/served.json"
python3 - "$W/served.json" <<'PY' || fail "served file does not carry Lidarr's metadata"
import json,sys
t={k.lower():v for k,v in json.load(open(sys.argv[1]))["format"].get("tags",{}).items()}
aa=t.get("album_artist") or t.get("albumartist")
assert t.get("artist")=="Komiku", f"served artist={t.get('artist')!r}"
assert aa=="Komiku", f"served albumartist={aa!r} (expected Komiku, supplied by Lidarr)"
# The recording is "trackid", and the track on the release is "releasetrackid".
ids=(t.get("musicbrainz_trackid"),t.get("musicbrainz_releasetrackid"))
assert ids==("c6c102b4-755a-4fff-ab96-f2bbd6d39deb","7fe0e7ac-d373-4c34-9a47-f4582ed345ef"), f"served MusicBrainz ids={ids}"
assert (t.get("date") or "").startswith("2020-05-03"), f"served date={t.get('date')!r} (expected Lidarr's 2020-05-03)"
# Likewise the release is "albumid"; what Lidarr calls the album is the release group.
ids=(t.get("musicbrainz_albumid"),t.get("musicbrainz_releasegroupid"))
assert ids==("59d2fc91-8a6a-45da-9e12-51b01d2a50d7","0520eabc-e117-48ce-b229-a6ea84c349aa"), f"served MusicBrainz album ids={ids}"
print("  [ok] served file carries Lidarr-supplied metadata absent from the backing file:")
print("       artist=%r albumartist=%r date=%r title=%r" % (t.get("artist"), aa, t.get("date"), t.get("title")))
PY
# served file carries the embedded cover (Lidarr's art spliced into the view);
# the backing file has none, so an attached_pic stream must be musefs-generated.
ffprobe -hide_banner -loglevel error -show_streams -of json "$SERVED" > "$W/served-streams.json"
python3 - "$W/served-streams.json" <<'PY' || fail "served file has no embedded cover art"
import json,sys
streams=json.load(open(sys.argv[1])).get("streams",[])
assert any(s.get("disposition",{}).get("attached_pic") for s in streams), "no attached_pic stream"
print("  [ok] served file carries embedded cover art")
PY
echo "=== upgrade ==="
audio(){ ffmpeg -hide_banner -loglevel error -i "$1" -map 0:a -f md5 -; }
fusermount3 -u "$W/mnt"; wait "$MOUNT_PID" 2>/dev/null; MOUNT_PID=""
# The same track with different audio, imported over the first the way Lidarr's
# own download handling does it: replacing what the album has.
NEW="$W/downloads/Komiku-upgrade/01 - The calling.flac"; mkdir -p "$(dirname "$NEW")"
ffmpeg -hide_banner -loglevel error -y -i "$BACKING" -af volume=0.5 -map_metadata 0 "$NEW" || fail "ffmpeg upgrade"
[ "$(audio "$BACKING")" != "$(audio "$NEW")" ] || fail "the upgrade has the same audio"
CMD=$(curl -sS -G -H "X-Api-Key: $KEY" "$B/manualimport" --data-urlencode "folder=$(dirname "$NEW")" \
  --data-urlencode "artistId=$ART_ID" --data-urlencode "replaceExistingFiles=true" --data-urlencode "filterExistingFiles=false" |
  jq1 "json.dumps({'name':'ManualImport','importMode':'copy','replaceExistingFiles':True,'files':[{'path':x['path'],'artistId':x['artist']['id'],'albumId':x['album']['id'],'albumReleaseId':x['albumReleaseId'],'trackIds':[t['id'] for t in x['tracks']],'quality':x['quality']} for x in d]})")
STAMP="$(stat -L -c %i "$LIBFILE")"
api -X POST "$B/command" -d "$CMD" >/dev/null
synced(){ python3 - "$W/store/store.db" "$LIBFILE" <<'PY'
import os,sqlite3,sys
rows=sqlite3.connect(sys.argv[1]).execute("SELECT backing_ino FROM tracks").fetchall()
sys.exit(0 if [r[0] % 2**64 for r in rows]==[os.stat(sys.argv[2]).st_ino] else 1)
PY
}
for _ in $(seq 1 30); do [ -e "$LIBFILE" ] && [ "$(stat -L -c %i "$LIBFILE")" != "$STAMP" ] && synced && break; sleep 1; done
[ "$LIBFILE" -ef "$NEW" ] || fail "Lidarr did not replace the library entry"
synced || fail "the store does not hold the upgrade, and only it"
reown "$W/store"
"$MUSEFS" mount "$W/mnt" --db "$W/store/store.db" & MOUNT_PID=$!
for _ in $(seq 1 30); do mountpoint -q "$W/mnt" && break; sleep 1; done
SERVED="$(find "$W/mnt" -name '*.flac')"; [ "$(printf '%s\n' "$SERVED" | grep -c .)" = 1 ] || fail "expected one served file: $SERVED"
[ "$(audio "$SERVED")" = "$(audio "$NEW")" ] || fail "the mount does not serve the upgraded audio"
echo "  [ok] the mount serves the upgrade, and only it"
if [ "$LINK_MODE" = hardlink ]; then
  # What a download client does when it is done seeding. The other name goes, which
  # moves the file's ctime, and Lidarr sends no event for it.
  rm "$NEW"
  [ "$(audio "$SERVED")" = "$(audio "$LIBFILE")" ] || fail "the mount stopped serving the file when its download was deleted"
  echo "  [ok] still served once the download is deleted"
fi
echo "lidarr-e2e ($LINK_MODE): PASS"
