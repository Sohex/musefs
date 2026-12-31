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
# Then come the other events: a rename, an upgrade from MP3 to FLAC, an album and an
# artist deleted with their files, and an album deleted whose files are kept.
#
# Last come the rarer ones: syncs that overlap, an upgrade in which musefs refuses one of
# two files, and a switch to the other link mode and back.
#
# Two runs can go side by side, with a LIDARR_HOST_PORT and a MOCK_PORT for each.
#
# Usage: [LINK_MODE=symlink|hardlink] scripts/lidarr-e2e/run-e2e.sh /path/to/musefs
set -uo pipefail
MUSEFS="${1:?usage: run-e2e.sh /path/to/musefs}"
: "${DOCKER:=docker}"
: "${LIDARR_HOST_PORT:=8686}"
: "${MOCK_PORT:=9701}"   # and the two after it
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
fail(){ echo "FAIL: $*" >&2
  [ -f "$W/store/sync.log" ] && { echo "--- syncs ---"; tail -n 60 "$W/store/sync.log"
    echo "--- lidarr log ---"; "$DOCKER" exec "$CID" sh -c 'tail -n 40 /config/logs/lidarr.txt'; } >&2; exit 1; }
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
# Unbuffered, for sync.log to have what a sync says while it still waits.
printf 'export MUSEFS_LIDARR_API_KEY=%s\nexport MUSEFS_LIDARR_LINK_MODE=%s\nexport PYTHONUNBUFFERED=1\n' "$KEY" "$LINK_MODE" > "$W/bin/env.sh"

# The sync runs the binary itself. It is linked against the host's glibc and the
# container is musl, so it goes in with its loader and libraries.
mkdir "$W/bin/lib"; cp "$MUSEFS" "$W/bin/lib/musefs"
for l in $(ldd "$MUSEFS" | grep -o '/[^ ]*'); do cp -L "$l" "$W/bin/lib/"; done
LOADER="$(basename "$(ldd "$MUSEFS" | grep -o '/[^ ]*ld-linux[^ ]*' | head -n1)")"
[ -n "$LOADER" ] || fail "no glibc loader in ldd $MUSEFS"
# The first scan after there is a file `hold` waits until `held` is gone. Others go on.
cat > "$W/bin/musefs" <<EOF
#!/bin/sh
if [ "\$1" = scan ] && mv /musefs/bin/hold /musefs/bin/held 2>/dev/null; then
  while [ -e /musefs/bin/held ]; do sleep 0.1; done
fi
exec /musefs/bin/lib/$LOADER --library-path /musefs/bin/lib /musefs/bin/lib/musefs "\$@"
EOF
chmod +x "$W/bin/musefs"

# One mount holds the downloads and the library: a hard link cannot cross two.
echo "=== mocks ==="
python3 "$HERE/mock_metadata.py" --port "$MOCK_PORT" --two-tracks-while "$W/two-tracks" >"$W/m1.log" 2>&1 & M1=$!
python3 "$HERE/mock_indexer.py"  --port $((MOCK_PORT + 1)) >"$W/m2.log" 2>&1 & M2=$!
python3 "$HERE/mock_qbit.py" --port $((MOCK_PORT + 2)) --hash $BTIH --category music --save-path "$W/downloads" --content-path "$DL" >"$W/m3.log" 2>&1 & M3=$!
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
python3 -c "import sqlite3;c=sqlite3.connect('$DB');c.execute(\"INSERT OR REPLACE INTO Config (Key,Value) VALUES ('metadatasource',?)\",('http://$HC:$MOCK_PORT/api/v0.4',));c.commit();c.close()" || fail "metadatasource"
"$DOCKER" start "$CID" >/dev/null
for _ in $(seq 1 90); do curl -fsS -H "X-Api-Key: $KEY" "$B/system/status" >/dev/null 2>&1 && break; sleep 2; done

echo "=== configure ==="
api -X POST "$B/rootfolder" -d "{\"name\":\"library\",\"path\":\"$LIB\",\"defaultQualityProfileId\":1,\"defaultMetadataProfileId\":1}" >/dev/null
MM=$(api "$B/config/mediamanagement"|jq1 "json.dumps({**d,'allowFingerprinting':'never','useScriptImport':True,'scriptImportPath':'/musefs/bin/import_wrapper.sh'})")
api -X PUT "$B/config/mediamanagement" -d "$MM" >/dev/null
api -X POST "$B/downloadclient?forceSave=true" -d "{\"enable\":true,\"protocol\":\"torrent\",\"priority\":1,\"name\":\"qb\",\"implementation\":\"QBittorrent\",\"configContract\":\"QBittorrentSettings\",\"fields\":[{\"name\":\"host\",\"value\":\"$HC\"},{\"name\":\"port\",\"value\":$((MOCK_PORT + 2))},{\"name\":\"useSsl\",\"value\":false},{\"name\":\"username\",\"value\":\"x\"},{\"name\":\"password\",\"value\":\"x\"},{\"name\":\"musicCategory\",\"value\":\"music\"}]}" >/dev/null
api -X POST "$B/indexer?forceSave=true" -d "{\"enable\":true,\"enableRss\":false,\"enableAutomaticSearch\":true,\"enableInteractiveSearch\":true,\"protocol\":\"torrent\",\"priority\":25,\"name\":\"idx\",\"implementation\":\"Torznab\",\"configContract\":\"TorznabSettings\",\"fields\":[{\"name\":\"baseUrl\",\"value\":\"http://$HC:$((MOCK_PORT + 1))\"},{\"name\":\"apiPath\",\"value\":\"/api\"},{\"name\":\"categories\",\"value\":[3040]},{\"name\":\"minimumSeeders\",\"value\":1}]}" >/dev/null
api -X POST "$B/notification?forceSave=true" -d '{"onReleaseImport":true,"onRename":true,"onAlbumDelete":true,"onArtistDelete":true,"name":"musefs","implementation":"CustomScript","configContract":"CustomScriptSettings","fields":[{"name":"path","value":"/musefs/bin/sync_wrapper.sh"}]}' >/dev/null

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
# Have Lidarr carry out the command $1, and wait for it to be done.
lidarr_command(){
  local id state=""
  id=$(api -X POST "$B/command" -d "$1" | jq1 "d['id']") || fail "Lidarr does not take the command $1"
  for _ in $(seq 1 120); do
    state=$(api "$B/command/$id" | jq1 "d['status']")
    case $state in completed) return;; queued|started) sleep 0.5;; *) break;; esac
  done
  fail "Lidarr's command is $state: $1"
}
# Import what is in the folder, in place of what the album has.
manual_import(){
  local cmd
  cmd=$(curl -sS -G -H "X-Api-Key: $KEY" "$B/manualimport" --data-urlencode "folder=$1" \
    --data-urlencode "artistId=$ART_ID" --data-urlencode "replaceExistingFiles=true" --data-urlencode "filterExistingFiles=false" |
    jq1 "json.dumps({'name':'ManualImport','importMode':'copy','replaceExistingFiles':True,'files':[{'path':x['path'],'artistId':x['artist']['id'],'albumId':x['album']['id'],'albumReleaseId':x['albumReleaseId'],'trackIds':[t['id'] for t in x['tracks']],'quality':x['quality']} for x in d]})") ||
    fail "Lidarr cannot import $1"
  lidarr_command "$cmd"
}
audio(){ ffmpeg -hide_banner -loglevel error -i "$1" -map 0:a -f md5 -; }
fusermount3 -u "$W/mnt"; wait "$MOUNT_PID" 2>/dev/null; MOUNT_PID=""
# The same track with different audio, imported over the first the way Lidarr's
# own download handling does it: replacing what the album has.
NEW="$W/downloads/Komiku-upgrade/01 - The calling.flac"; mkdir -p "$(dirname "$NEW")"
ffmpeg -hide_banner -loglevel error -y -i "$BACKING" -af volume=0.5 -map_metadata 0 "$NEW" || fail "ffmpeg upgrade"
[ "$(audio "$BACKING")" != "$(audio "$NEW")" ] || fail "the upgrade has the same audio"
STAMP="$(stat -L -c %i "$LIBFILE")"
manual_import "$(dirname "$NEW")"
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

# From here on Lidarr says itself where a file is, and the wrapper when a sync is done.
events(){ wc -l < "$W/store/events.log"; }
# Wait for the sync of event $1 that comes after the first $2 syncs.
wait_sync(){
  local new
  for _ in $(seq 1 60); do
    new="$(tail -n "+$(($2 + 1))" "$W/store/events.log" | grep "^$1 ")" && break; sleep 1
  done
  [ "$new" = "$1 0" ] || fail "expected one $1 sync that succeeds, got: '$new'"
}
library_file(){ api "$B/trackfile?artistId=$ART_ID" | jq1 "d[0]['path'] if len(d)==1 else ''"; }
album_id(){ api "$B/album?artistId=$ART_ID" | jq1 "d[0]['id'] if d else ''"; }
stage(){ # a new download $1, of the first one's audio at volume $2
  mkdir -p "$(dirname "$1")"
  ffmpeg -hide_banner -loglevel error -y -i "$BACKING" -af "volume=$2" -map_metadata 0 "$1" || fail "ffmpeg $1"
  sha256sum "$1" >> "$W/downloads.sha256"
}
store_rows(){ python3 - "$W/store/store.db" <<'PY'
import sqlite3,sys
c=sqlite3.connect(sys.argv[1])
for row in c.execute("SELECT id, backing_path FROM tracks ORDER BY id").fetchall():
    print(row, c.execute("SELECT key, value, value_blob FROM tags WHERE track_id=? ORDER BY 1,2,3", row[:1]).fetchall(),
          c.execute("SELECT count(*) FROM track_art WHERE track_id=?", row[:1]).fetchone())
PY
}
remount(){
  if [ -n "$MOUNT_PID" ]; then fusermount3 -u "$W/mnt"; wait "$MOUNT_PID" 2>/dev/null; fi
  reown "$W/store"
  "$MUSEFS" mount "$W/mnt" --db "$W/store/store.db" & MOUNT_PID=$!
  for _ in $(seq 1 30); do mountpoint -q "$W/mnt" && return; sleep 1; done
  fail "no mount"
}
# Two failed reads are not the same audio.
same_audio(){
  local a b
  a="$(audio "$1")" && b="$(audio "$2")" && [ -n "$a" ] && [ "$a" = "$b" ]
}
# -ef holds for either kind of link.
linked_as_set(){
  if [ "$LINK_MODE" = symlink ]; then [ -L "$1" ]; else [ ! -L "$1" ]; fi || fail "$1 is not a $LINK_MODE: $(ls -l "$1")"
}
# The store and the mount have the one file $1, with Lidarr's tags, and it is download $2.
only_serves(){
  [ -e "$1" ] || fail "Lidarr's file is not there: '$1'"
  [ "$1" -ef "$2" ] || fail "$1 is not $2"
  linked_as_set "$1"
  python3 - "$W/store/store.db" "$1" <<'PY' || fail "the store does not have $1, and only it"
import os,sqlite3,sys
rows=[r[0] for r in sqlite3.connect(sys.argv[1]).execute("SELECT backing_path FROM tracks")]
rows=[r if isinstance(r,bytes) else os.fsencode(r) for r in rows]
assert rows==[os.fsencode(os.path.realpath(sys.argv[2]))], rows
PY
  remount
  local served; served="$(find "$W/mnt" -type f)" || fail "cannot list the mount"
  [ "$(printf '%s\n' "$served" | grep -c .)" = 1 ] || fail "expected one served file: $served"
  [ "${served##*.}" = "${2##*.}" ] || fail "$served is served for $2"
  same_audio "$served" "$2" || fail "the mount does not serve the audio of $2"
  ffprobe -hide_banner -loglevel error -show_format -of json "$served" | python3 -c '
import json,sys
t={k.lower():v for k,v in json.load(sys.stdin)["format"].get("tags",{}).items()}
got=(t.get("artist"),t.get("album_artist") or t.get("albumartist"),t.get("title"),(t.get("date") or "")[:10])
assert got==("Komiku","Komiku","The calling","2020-05-03"), got' || fail "the mount does not serve Lidarr's tags"
}
serves_nothing(){
  local left
  left="$(store_rows)" || fail "cannot read the store"
  [ -z "$left" ] || fail "the store still has: $left"
  remount
  left="$(find "$W/mnt" -type f)" || fail "cannot list the mount"
  [ -z "$left" ] || fail "the mount still has: $left"
}
downloads_untouched(){ sha256sum --quiet -c "$W/downloads.sha256" || fail "a download was changed or deleted"; }
# Lidarr deletes the file $1 while it runs the script, and either can be done first.
wait_deleted(){
  for _ in $(seq 1 60); do [ ! -e "$1" ] && [ ! -L "$1" ] && return; sleep 0.5; done
  fail "Lidarr did not delete $1"
}
wait_album(){
  ALBID=""; for _ in $(seq 1 40); do ALBID="$(album_id 2>/dev/null)"; [ -n "$ALBID" ] && break; sleep 2; done
  [ -n "$ALBID" ] || fail "Lidarr has no album"
  # It can still be at the refresh that brought the album, and the scan after that.
  for _ in $(seq 1 60); do
    [ "$(api "$B/command" | jq1 "sum(c['status'] in ('queued','started') for c in d)")" = 0 ] && return; sleep 1
  done
  fail "Lidarr does not get done with its commands"
}
sha256sum "$BACKING" > "$W/downloads.sha256"
[ "$LINK_MODE" = symlink ] && sha256sum "$NEW" >> "$W/downloads.sha256"

echo "=== rename ==="
NOW="$(library_file)"; CONTENT="$W/content.flac"; cp "$NOW" "$CONTENT"; INO="$(stat -L -c %i "$NOW")"
NAMING=$(api "$B/config/naming" | jq1 "json.dumps({**d,'renameTracks':True,'standardTrackFormat':'Renamed {track:00} - {Track Title}'})")
api -X PUT "$B/config/naming" -d "$NAMING" >/dev/null
RENAME=$(api "$B/rename?artistId=$ART_ID" | jq1 "json.dumps({'name':'RenameFiles','artistId':$ART_ID,'files':[x['trackFileId'] for x in d]})")
SEEN=$(events); lidarr_command "$RENAME"; wait_sync Rename "$SEEN"
RENAMED="$(library_file)"
[ "$RENAMED" != "$NOW" ] && [ ! -e "$NOW" ] && [ ! -L "$NOW" ] || fail "Lidarr did not rename $NOW: $RENAMED"
[ "$(stat -L -c %i "$RENAMED")" = "$INO" ] || fail "$RENAMED is another file"
if [ "$LINK_MODE" = symlink ]; then only_serves "$RENAMED" "$NEW"; else only_serves "$RENAMED" "$RENAMED"; fi
cmp "$RENAMED" "$CONTENT" || fail "the rename changed the file"
downloads_untouched
echo "  [ok] the mount serves the renamed file, and only it: $(basename "$RENAMED")"

echo "=== delete an album with its files ==="
wait_album
SEEN=$(events); api -X DELETE "$B/album/$ALBID?deleteFiles=true&addImportListExclusion=false" >/dev/null; wait_sync AlbumDeleted "$SEEN"
wait_deleted "$RENAMED"
serves_nothing; downloads_untouched
echo "  [ok] its track is gone, and the downloads are not"

echo "=== upgrade from MP3 to FLAC ==="
lidarr_command "{\"name\":\"RefreshArtist\",\"artistId\":$ART_ID}"; wait_album
MP3="$W/downloads/Komiku-mp3/01 - The calling.mp3"; stage "$MP3" 0.8
SEEN=$(events); manual_import "$(dirname "$MP3")"; wait_sync AlbumDownload "$SEEN"
OLD="$(library_file)"; only_serves "$OLD" "$MP3"
FLAC="$W/downloads/Komiku-flac/01 - The calling.flac"; stage "$FLAC" 0.6
SEEN=$(events); manual_import "$(dirname "$FLAC")"; wait_sync AlbumDownload "$SEEN"
NOW="$(library_file)"
[ ! -e "$OLD" ] && [ ! -L "$OLD" ] || fail "Lidarr did not replace $OLD"
only_serves "$NOW" "$FLAC"; downloads_untouched
echo "  [ok] the mount serves the FLAC, and no longer the MP3"

echo "=== delete an artist with the files ==="
SEEN=$(events); api -X DELETE "$B/artist/$ART_ID?deleteFiles=true&addImportListExclusion=false" >/dev/null; wait_sync ArtistDeleted "$SEEN"
wait_deleted "$NOW"
serves_nothing; downloads_untouched
echo "  [ok] the artist's track is gone, and the downloads are not"

echo "=== delete an album and keep its files ==="
ART_ID=$(api -X POST "$B/artist" -d "$ADD" | jq1 "d['id']") || fail "artist not added again"
wait_album
# The MP3, since Lidarr keeps the record of the deleted FLAC for a while, and refuses
# another file at the same path until then.
SEEN=$(events); manual_import "$(dirname "$MP3")"; wait_sync AlbumDownload "$SEEN"
NOW="$(library_file)"; only_serves "$NOW" "$MP3"; BEFORE="$(store_rows)" || fail "cannot read the store"
SEEN=$(events); api -X DELETE "$B/album/$ALBID?deleteFiles=false&addImportListExclusion=false" >/dev/null; wait_sync AlbumDeleted "$SEEN"
LEFT="$(album_id)" || fail "Lidarr does not say which albums it has"
[ -z "$LEFT" ] || fail "Lidarr still has the album"
AFTER="$(store_rows)" || fail "cannot read the store"
[ "$AFTER" = "$BEFORE" ] || fail "the track changed: $AFTER"
only_serves "$NOW" "$MP3"; downloads_untouched
echo "  [ok] its track is still served, with Lidarr's tags"

# Names that no file had yet: Lidarr keeps the records of deleted files for a while, and
# refuses another file at the same path until then.
name_files(){
  local naming
  naming=$(api "$B/config/naming" | jq1 "json.dumps({**d,'renameTracks':True,'standardTrackFormat':'$1 {track:00} - {Track Title}'})") || fail "no naming settings"
  api -X PUT "$B/config/naming" -d "$naming" >/dev/null
}
sync_log(){ wc -l < "$W/store/sync.log"; }
logged_after(){ tail -n "+$(($1 + 1))" "$W/store/sync.log"; }
# Wait for the held sync, and then for another to say that it waits, after line $1 of the log.
wait_held(){
  for _ in $(seq 1 150); do [ -e "$W/bin/held" ] && return; sleep 0.2; done
  fail "no sync got to its scan"
}
wait_waiting(){
  for _ in $(seq 1 150); do
    grep -q "waiting for another sync to finish" <<< "$(logged_after "$1")" && return; sleep 0.2
  done
  fail "the second sync does not wait for the first"
}
# The second sync does nothing while the first is held: none is done, a while after.
none_done(){
  sleep 3
  [ "$(events)" = "$1" ] || fail "a sync went ahead of the one that is held: $(tail -n "+$(($1 + 1))" "$W/store/events.log")"
}
# The syncs after the first $1 are these, in whatever order they say so, and all succeed.
wait_syncs(){
  local seen="$1" got want; shift
  want="$(printf '%s 0\n' "$@" | sort)"
  for _ in $(seq 1 60); do [ "$(events)" -ge $((seen + $#)) ] && break; sleep 0.5; done
  got="$(tail -n "+$((seen + 1))" "$W/store/events.log" | sort)"
  [ "$got" = "$want" ] || fail "expected the syncs '$want', got '$got'"
}
delete_album(){ api -X DELETE "$B/album/$ALBID?deleteFiles=true&addImportListExclusion=false" >/dev/null; }

echo "=== --all, and an import while it runs ==="
SEEN=$(events); api -X DELETE "$B/artist/$ART_ID?deleteFiles=true&addImportListExclusion=false" >/dev/null; wait_sync ArtistDeleted "$SEEN"
serves_nothing
name_files Overlap
ART_ID=$(api -X POST "$B/artist" -d "$ADD" | jq1 "d['id']") || fail "artist not added again"
wait_album
OLD="$W/downloads/overlap-old/01 - The calling.mp3"; stage "$OLD" 0.75
SEEN=$(events); manual_import "$(dirname "$OLD")"; wait_sync AlbumDownload "$SEEN"
only_serves "$(library_file)" "$OLD"
NEW="$W/downloads/overlap-new/01 - The calling.flac"; stage "$NEW" 0.7
SEEN=$(events); LOGGED=$(sync_log); touch "$W/bin/hold"
"$DOCKER" exec "$CID" /musefs/bin/sync_wrapper.sh --all & FIRST=$!
wait_held
( manual_import "$(dirname "$NEW")" ) & SECOND=$!
wait_waiting "$LOGGED"; none_done "$SEEN"
rm "$W/bin/held"
wait "$FIRST" || fail "--all failed"
wait "$SECOND" || fail "the import failed"
wait_syncs "$SEEN" All AlbumDownload
only_serves "$(library_file)" "$NEW"; downloads_untouched
echo "  [ok] the mount serves the import, and only it"

echo "=== delete an album while its import is synced ==="
NEW="$W/downloads/overlap-deleted/01 - The calling.mp3"; stage "$NEW" 0.65
SEEN=$(events); LOGGED=$(sync_log); touch "$W/bin/hold"
( manual_import "$(dirname "$NEW")" ) & FIRST=$!
wait_held
NOW="$(library_file)"; [ "$NOW" -ef "$NEW" ] || fail "Lidarr did not import $NEW"
delete_album & SECOND=$!
wait_waiting "$LOGGED"; none_done "$SEEN"
rm "$W/bin/held"
wait "$FIRST" || fail "the import failed"
wait "$SECOND" || fail "the album was not deleted"
wait_syncs "$SEEN" AlbumDownload AlbumDeleted
wait_deleted "$NOW"
serves_nothing; downloads_untouched
echo "  [ok] its track is gone, and the downloads are not"

echo "=== an upgrade with a file that musefs refuses ==="
# Import the folder $1 as a person does who says which track each file is. Lidarr does not
# find that out by itself from a fragmented M4A.
import_by_hand(){
  local cmd
  curl -sS -G -H "X-Api-Key: $KEY" "$B/manualimport" --data-urlencode "folder=$1" \
    --data-urlencode "artistId=$ART_ID" --data-urlencode "replaceExistingFiles=true" --data-urlencode "filterExistingFiles=false" > "$W/files.json"
  api "$B/track?artistId=$ART_ID" > "$W/tracks.json"; api "$B/album?artistId=$ART_ID" > "$W/albums.json"
  cmd=$(python3 - "$W" "$ART_ID" <<'PY'
import json,os,sys
files,tracks,(album,)=(json.load(open(f"{sys.argv[1]}/{n}.json")) for n in ("files","tracks","albums"))
release,=(r["id"] for r in album["releases"] if r["monitored"])
ids={t["title"]: t["id"] for t in tracks}
assert len(files)==len(ids)==2, (files, ids)
title=lambda path: os.path.splitext(os.path.basename(path))[0].split(" - ")[1]
print(json.dumps({"name":"ManualImport","importMode":"copy","replaceExistingFiles":True,"files":[
    {"path":f["path"],"artistId":int(sys.argv[2]),"albumId":album["id"],"albumReleaseId":release,
     "trackIds":[ids[title(f["path"])]],"quality":f["quality"]} for f in files]}))
PY
  ) || fail "Lidarr cannot import $1"
  lidarr_command "$cmd"
}
stage_second(){ # as `stage`, for the track that the mock adds, with more options for ffmpeg
  # At another volume than the first, or nobody could tell if the two are swapped.
  local file="$1" volume="$2"; shift 2
  ffmpeg -hide_banner -loglevel error -y -i "$BACKING" -af "volume=$volume" -map_metadata -1 -metadata ARTIST=Komiku \
    -metadata ALBUM="The adventure goes on, vol.1" -metadata TITLE="The answer" -metadata track=2 "$@" "$file" || fail "ffmpeg $file"
  sha256sum "$file" >> "$W/downloads.sha256"
}
library_track(){ # Lidarr's file of the track $1
  local id; id=$(api "$B/track?artistId=$ART_ID" | jq1 "[t['trackFileId'] for t in d if t['title']=='$1'][0]") || fail "no track $1"
  api "$B/trackfile/$id" | jq1 "d['path']"
}
# All that the store has of the file $1, as JSON.
whole_row(){ python3 - "$W/store/store.db" "$1" <<'PY'
import json,os,sqlite3,sys
c=sqlite3.connect(sys.argv[1]); c.row_factory=sqlite3.Row
row,=(r for r in map(dict, c.execute("SELECT * FROM tracks"))
      if r["backing_path"] in (sys.argv[2], os.fsencode(sys.argv[2])))
of=lambda table: [dict(r) for r in c.execute(f"SELECT * FROM {table} WHERE track_id=? ORDER BY 1,2,3,4", (row["id"],))]
print(json.dumps({"track": row, "tags": of("tags"), "art": of("track_art")}, default=repr))
PY
}
# The row $2 is $1, but for the note in the plugin's own marker that the album has left the
# file. Writing that note raises the version, and sets the time.
only_noted_left(){ python3 - "$1" "$2" <<'PY'
import json,sys
before,after=map(json.loads, sys.argv[1:])
assert after["track"].pop("content_version") > before["track"].pop("content_version")
assert after["track"].pop("updated_at") >= before["track"].pop("updated_at")
notes=[t for t in before["tags"] if t["key"]=="musefs_lidarr_managed" and t["value"].startswith("[")]
note,=notes
use=json.loads(note["value"]); assert use[-1] is False, use
note["value"]=json.dumps([*use[:-1], True], separators=(",",":"))
for part in before:
    assert after[part]==before[part], (part, before[part], after[part])
PY
}
# The store has a row for each of these paths, and no other.
rows_are(){
  python3 - "$W/store/store.db" "$@" <<'PY' || fail "the store does not have these, and only these: $*"
import os,sqlite3,sys
rows=[r[0] for r in sqlite3.connect(sys.argv[1]).execute("SELECT backing_path FROM tracks")]
rows=sorted(r if isinstance(r,bytes) else os.fsencode(r) for r in rows)
assert rows==sorted(map(os.fsencode, sys.argv[2:])), rows
PY
}
served_files(){ find "$W/mnt" -type f | grep -c .; }
# One file in the mount has the title $1, with Lidarr's tags, and the audio of $2.
plays(){
  local f found=""
  while IFS= read -r f; do
    ffprobe -hide_banner -loglevel error -show_format -of json "$f" 2>/dev/null | python3 -c '
import json,sys
t={k.lower():v for k,v in json.load(sys.stdin).get("format",{}).get("tags",{}).items()}
got=(t.get("title"),t.get("artist"),t.get("album_artist") or t.get("albumartist"),(t.get("date") or "")[:10])
sys.exit(got!=(sys.argv[1],"Komiku","Komiku","2020-05-03"))' "$1" || continue
    [ -z "$found" ] || fail "$1 is in the mount twice: $found, $f"
    found="$f"
  done < <(find "$W/mnt" -type f)
  [ -n "$found" ] || fail "the mount does not serve $1 with Lidarr's tags"
  same_audio "$found" "$2" || fail "the mount does not serve the audio of $2"
}
name_files Refused; touch "$W/two-tracks"
lidarr_command "{\"name\":\"RefreshArtist\",\"artistId\":$ART_ID}"; wait_album
D="$W/downloads/both"; stage "$D/01 - The calling.flac" 0.6; stage_second "$D/02 - The answer.flac" 0.55
SEEN=$(events); import_by_hand "$D"; wait_sync AlbumDownload "$SEEN"
OLD_ROW="$(realpath "$(library_track "The answer")")"
rows_are "$(realpath "$(library_track "The calling")")" "$OLD_ROW"
BEFORE="$(whole_row "$OLD_ROW")" || fail "no row for $OLD_ROW"

D="$W/downloads/refused"; stage "$D/01 - The calling.flac" 0.5
BAD="$D/02 - The answer.m4a"; stage_second "$BAD" 0.45 -c:a aac -movflags frag_keyframe+empty_moov
SEEN=$(events); LOGGED=$(sync_log); import_by_hand "$D"; wait_sync AlbumDownload "$SEEN"
echo "  [ok] the sync succeeds"
NOW="$(library_track "The answer")"; [ "$NOW" -ef "$BAD" ] || fail "Lidarr did not import $BAD"
grep -qF "musefs-lidarr-sync: skipped $(realpath "$NOW"):" <<< "$(logged_after "$LOGGED")" || fail "the sync does not name $NOW"
echo "  [ok] it names the refused file"
AFTER="$(whole_row "$OLD_ROW")" || fail "the row of the old file is gone"
only_noted_left "$BEFORE" "$AFTER" || fail "the row of the old file changed: $AFTER"
rows_are "$(realpath "$(library_track "The calling")")" "$OLD_ROW"
echo "  [ok] the old track keeps its row"
remount
plays "The calling" "$D/01 - The calling.flac"
echo "  [ok] the mount serves the other new file"
if [ "$LINK_MODE" = symlink ]; then
  plays "The answer" "$W/downloads/both/02 - The answer.flac"
  [ "$(served_files)" = 2 ] || fail "expected two served files"
  echo "  [ok] and the old one of the track that was refused"
else
  [ ! -e "$OLD_ROW" ] || fail "Lidarr did not delete $OLD_ROW"
fi
downloads_untouched

D="$W/downloads/good"; stage "$D/01 - The calling.flac" 0.4; stage_second "$D/02 - The answer.flac" 0.45
SEEN=$(events); import_by_hand "$D"; wait_sync AlbumDownload "$SEEN"
rows_are "$(realpath "$(library_track "The calling")")" "$(realpath "$(library_track "The answer")")"
remount
plays "The calling" "$D/01 - The calling.flac"; plays "The answer" "$D/02 - The answer.flac"
[ "$(served_files)" = 2 ] || fail "expected two served files"
downloads_untouched
echo "  [ok] a good download replaces both"

echo "=== switch the link mode ==="
SEEN=$(events); delete_album; wait_sync AlbumDeleted "$SEEN"; serves_nothing
name_files Switched; rm "$W/two-tracks"
lidarr_command "{\"name\":\"RefreshArtist\",\"artistId\":$ART_ID}"; wait_album
switch_mode(){
  if [ "$LINK_MODE" = symlink ]; then LINK_MODE=hardlink; else LINK_MODE=symlink; fi
  sed -i "s/^export MUSEFS_LIDARR_LINK_MODE=.*/export MUSEFS_LIDARR_LINK_MODE=$LINK_MODE/" "$W/bin/env.sh"
}
import_as_set(){ # the download $1, which has to be there as a link of the mode that is set
  SEEN=$(events); manual_import "$(dirname "$1")"; wait_sync AlbumDownload "$SEEN"
  NOW="$(library_file)"; only_serves "$NOW" "$1"
  if [ "$LINK_MODE" = symlink ]; then rows_are "$1"; else rows_are "$NOW"; fi
  downloads_untouched
}
ONE="$W/downloads/switch-1/01 - The calling.flac"; stage "$ONE" 0.35
TWO="$W/downloads/switch-2/01 - The calling.flac"; stage "$TWO" 0.3
THREE="$W/downloads/switch-3/01 - The calling.flac"; stage "$THREE" 0.25
import_as_set "$ONE"
switch_mode; import_as_set "$TWO"; echo "  [ok] to $LINK_MODE, with a new download"
switch_mode; import_as_set "$TWO"; echo "  [ok] to $LINK_MODE, with the same one"
switch_mode; import_as_set "$TWO"; echo "  [ok] to $LINK_MODE, with the same one"
switch_mode; import_as_set "$THREE"; echo "  [ok] to $LINK_MODE, with a new download"

BAD="$(grep -vE '^[A-Za-z]+ 0$' "$W/store/events.log")" && fail "a sync failed, or had no event: $BAD"
echo "lidarr-e2e ($LINK_MODE): PASS"
