from __future__ import annotations

import os
import sys
from collections import Counter, defaultdict
from dataclasses import dataclass

from musefs_common import (
    SCAN_TIMEOUT_SECONDS,
    ArtImage,
    ScanError,
    SyncStats,
    check_schema_version,
    connect,
    delete_tracks,
    path_value,
    prune_missing,
    realpath_key,
    run_scan,
    sniff_mime,
    sync_files,
    tags_for_track,
    track_id_for_path,
    track_ids_by_tag,
    track_ids_for_paths,
)

from .errors import ConfigError, LidarrApiError
from .events import EventType, LidarrEvent
from .import_link import LinkMode, parse_link_mode
from .mapping import MANAGED_KEY, MANAGED_VALUE, _album_cover_url, records_for_paths


@dataclass(frozen=True)
class SyncConfig:
    """musefs-side sync settings: DB path, link mode, autoscan, scanner binary."""

    db_path: str
    link_mode: LinkMode
    autoscan: bool = True
    musefs_bin: str = "musefs"


@dataclass(frozen=True)
class EventPayloads:
    """Lidarr API data for an event: paths plus track/album/artist lookups."""

    paths: list[str]
    track_files: list[dict]
    tracks: list[dict]
    albums_by_id: dict[int, dict]
    artists_by_id: dict[int, dict]
    art_by_album_id: dict[int, ArtImage]


def _env_bool(value: str | None, *, default: bool) -> bool:
    if value is None:
        return default
    return value.strip().lower() not in {"0", "false", "no", "off"}


def config_from_env(environ: dict[str, str] | None = None) -> SyncConfig:
    """Build a :class:`SyncConfig` from ``MUSEFS_*`` env vars.

    Raises ``ConfigError`` if ``MUSEFS_DB`` is unset.
    """
    env = os.environ if environ is None else environ
    db_path = env.get("MUSEFS_DB")
    if not db_path:
        raise ConfigError("MUSEFS_DB is required")
    return SyncConfig(
        db_path=db_path,
        link_mode=parse_link_mode(env),
        autoscan=_env_bool(env.get("MUSEFS_LIDARR_AUTOSCAN"), default=True),
        musefs_bin=env.get("MUSEFS_BIN") or "musefs",
    )


def scan_if_enabled(
    *, config: SyncConfig, paths: list[str], runner=run_scan, warning_printer=print
) -> None:
    """Run ``musefs scan``, then ``musefs revalidate``, over ``paths`` when autoscan
    is on and paths exist.

    ``scan`` adds the files the store does not have and leaves the rest alone, so
    one replaced since it was scanned would fail to open in the mount;
    ``revalidate`` re-probes those. A partial scan (exit 2: some file could not be ingested, the batch still
    committed) is logged and tolerated — the import went through, so writing the
    tags Lidarr has for the files that did land beats writing none (#647).
    """
    if not config.autoscan or not paths:
        return

    def there(paths):
        present = [path for path in paths if os.path.exists(path)]
        for path in sorted(set(paths) - set(present)):
            # `musefs` stops at one, and would leave the rest undone.
            warning_printer(
                f"musefs-lidarr-sync: not scanned, not there: {path!a}", file=sys.stderr
            )
        return present

    present = there(paths)
    for revalidate in (False, True):
        result = None
        while present:
            try:
                result = runner(
                    config.musefs_bin,
                    config.db_path,
                    present,
                    revalidate=revalidate,
                    timeout=SCAN_TIMEOUT_SECONDS,
                )
                break
            except ScanError as exc:
                before, present = present, there(present)
                if exc.kind != "failed" or len(present) == len(before):
                    raise  # not for one that went since it was looked for
        if result is not None and result.partial:
            warning_printer(f"musefs-lidarr-sync: {result.warning()}", file=sys.stderr)


def _has_store(config: SyncConfig) -> bool:
    """Whether a scan has made the store yet. Opening one that is not there would leave an
    empty file in its place."""
    if not os.path.exists(config.db_path):
        return False
    conn = connect(config.db_path)
    try:
        return conn.execute("PRAGMA user_version").fetchone()[0] != 0
    finally:
        conn.close()


def _log_skipped(skipped, *, warning_printer) -> None:
    for item in skipped:
        warning_printer(
            f"musefs-lidarr-sync: skipped {item.path}: {item.reason}",
            file=sys.stderr,
        )


def _log_invalid(invalid, *, warning_printer) -> None:
    for key, message in invalid:
        warning_printer(
            f"musefs-lidarr-sync: skipped {key}: invalid record: {message}",
            file=sys.stderr,
        )


def _collect_album_art(client, albums_by_id, *, warning_printer=print) -> dict[int, ArtImage]:
    """Fetch each album's cover art via ``client``; return ``{album_id: ArtImage}``.

    Albums with no cover image are skipped silently. A failed fetch is logged and
    skipped rather than aborting the sync (Lidarr custom scripts are
    fire-and-forget, so a partial sync beats none).
    """
    art_by_album_id: dict[int, ArtImage] = {}
    for album_id, album in albums_by_id.items():
        url = _album_cover_url(album)
        if not url:
            continue
        try:
            data = client.media_cover(url)
        except LidarrApiError as exc:
            warning_printer(
                f"musefs-lidarr-sync: art fetch failed for album {album_id}: {exc}",
                file=sys.stderr,
            )
            continue
        art_by_album_id[album_id] = ArtImage(data=data, mime=sniff_mime(data, url))
    return art_by_album_id


def sync_records(
    *,
    config: SyncConfig,
    event: LidarrEvent,
    track_files: list[dict],
    tracks: list[dict],
    albums_by_id: dict[int, dict],
    artists_by_id: dict[int, dict],
    art_by_album_id: dict[int, ArtImage] | None = None,
    warning_printer=print,
) -> SyncStats:
    """Map the event's paths to records and write their tags into the store.

    Paths with no matching track row (e.g. unscanned) are skipped and counted;
    the write runs in a single transaction that rolls back on error.
    """
    records, skipped_paths = records_for_paths(
        paths=event.paths,
        track_files=track_files,
        tracks=tracks,
        albums_by_id=albums_by_id,
        artists_by_id=artists_by_id,
        art_by_album_id=art_by_album_id,
    )
    _log_skipped(skipped_paths, warning_printer=warning_printer)

    stats = SyncStats(skipped=len(skipped_paths))
    conn = connect(config.db_path)
    try:
        check_schema_version(conn)
        present_records = []
        for record in records:
            if track_id_for_path(conn, record.key) is None:
                stats.skipped += 1
                warning_printer(
                    (
                        "musefs-lidarr-sync: skipped "
                        f"{record.key}: no matching musefs track row after scan"
                    ),
                    file=sys.stderr,
                )
                continue
            present_records.append(record)

        sync_files(conn, present_records, stats=stats)
        _log_invalid(stats.invalid, warning_printer=warning_printer)
        conn.commit()
        return stats
    except Exception:
        conn.rollback()
        raise
    finally:
        conn.close()


def _log_unreadable(unreadable, *, warning_printer) -> None:
    for _track_id, path, message in unreadable:
        warning_printer(
            f"musefs-lidarr-sync: kept store row for {path}: cannot stat it ({message})",
            file=sys.stderr,
        )


def sync_rename_prune(
    *, config: SyncConfig, previous_paths: list[str], warning_printer=print
) -> int:
    """Prune store rows for a rename's old paths; return the count pruned.

    No-op in symlink mode (the backing path is the unchanged real file). A path
    that cannot be stat'd keeps its row and is logged, so a rename that pruned
    nothing because the mount was unreachable is not silent (#692).
    """
    if config.link_mode is LinkMode.SYMLINK or not previous_paths:
        return 0

    previous_keys = [realpath_key(path) for path in previous_paths]
    conn = connect(config.db_path)
    try:
        check_schema_version(conn)  # never prune a store schema we don't understand (#545)
        ids = track_ids_for_paths(conn, previous_keys)
        unreadable = []
        pruned = prune_missing(conn, list(ids.values()), unreadable=unreadable)
        conn.commit()
        _log_unreadable(unreadable, warning_printer=warning_printer)
        return pruned
    except Exception:
        conn.rollback()
        raise
    finally:
        conn.close()


# Where a row has the release group Lidarr calls an album. Versions before 2.0.0
# wrote it as the release's id. MBIDs are unique, so looking in both is safe.
ALBUM_KEYS = ("musicbrainz_releasegroupid", "musicbrainz_albumid")
# And where it has the ids of its tracks.
TRACK_KEYS = ("musicbrainz_trackid", "musicbrainz_releasetrackid")


def _all_replaced(conn, track_id: int, present: set[str]) -> bool:
    """Whether every track on the row is among the ``present`` ids.

    By its recordings or by its release tracks, whichever answers: another release
    of an album shares only the recordings. A sync writes each id once per track, so
    the longer list counts the tracks, and a shorter one leaves some of them out
    (Lidarr has no recording id for every track) and proves nothing. Versions before
    2.0.0 wrote the two under each other's names, so neither is preferred.
    """
    tags = tags_for_track(conn, track_id)
    lists = [[tag.value for tag in tags if tag.key == key] for key in TRACK_KEYS]
    count = max(map(len, lists))
    return count > 0 and any(len(ids) == count and present.issuperset(ids) for ids in lists)


def managed_rows(config: SyncConfig) -> dict[str, dict[int, bytes]]:
    """The rows this plugin has written, by the id of the album each is of, with the path
    of each, for a sync to take before it asks Lidarr anything; see ``prune_superseded``."""
    if not _has_store(config):
        return {}
    conn = connect(config.db_path)
    try:
        check_schema_version(conn)
        rows = defaultdict(dict)
        for mbid, track_id, path in conn.execute(
            "SELECT album.value, id, backing_path FROM tracks "
            "JOIN tags AS album ON album.track_id = id "
            "JOIN tags AS marker ON marker.track_id = id "
            "WHERE marker.key = ? AND marker.value = ? AND marker.value_blob IS NULL "
            "AND album.key IN (?, ?) AND album.value_blob IS NULL",
            (MANAGED_KEY, MANAGED_VALUE, *ALBUM_KEYS),
        ):
            rows[mbid][track_id] = path
        return dict(rows)
    finally:
        conn.close()


def _tracks_written(conn, track_id: int, mbid: str) -> set[str]:
    """The ids of the tracks that this plugin wrote to the row for the album ``mbid``."""
    tags = {(tag.key, tag.value) for tag in tags_for_track(conn, track_id)}
    if (MANAGED_KEY, MANAGED_VALUE) not in tags or not any(
        (key, mbid) in tags for key in ALBUM_KEYS
    ):
        return set()
    return {value for key, value in tags if key in TRACK_KEYS}


def _still_written_for(conn, track_id: int, path: bytes, mbid: str) -> bool:
    """Whether the row is as ``managed_rows`` found it: at ``path``, for the album
    ``mbid``, and this plugin's."""
    row = conn.execute("SELECT backing_path FROM tracks WHERE id = ?", (track_id,)).fetchone()
    tags = {(tag.key, tag.value) for tag in tags_for_track(conn, track_id)}
    return (
        row == (path,)
        and (MANAGED_KEY, MANAGED_VALUE) in tags
        and any((key, mbid) in tags for key in ALBUM_KEYS)
    )


def prune_superseded(
    *,
    config: SyncConfig,
    rows_before: dict[str, dict[int, bytes]],
    track_files: list[dict],
    tracks: list[dict],
    albums_by_id: dict[int, dict],
    warning_printer=print,
) -> int:
    """Delete the rows an upgrade left behind; return how many (#829).

    In symlink mode the store is keyed by the download, so an upgrade gets a row
    of its own and the old one stays, and the mount shows the track twice. Lidarr
    does not say what it replaced, but ``track_files`` is every file it has for
    each album here, so a row goes when all of this holds:

    - this plugin wrote it (``MANAGED_KEY``), for one of these albums;
    - its path is not one of the files Lidarr has for that album;
    - every track on it is on one of those files, which is there and whose row has the
      track too, for that album. What Lidarr says is not enough: another artist can have
      the file as well, and its row then has the tags of that one.

    The last part is what keeps a library tree that is not there from looking like
    an upgrade of everything: a link that cannot be followed resolves to a path
    with no row, which stands in for nothing. Files are never touched.

    Only rows in ``rows_before`` go: those ``managed_rows`` found before the
    payloads were fetched. Another sync may have run since, as ``--all`` lets them do
    between two artists, and a row it wrote can be for a file these are too old to list.
    Each is looked up again here. The store as a whole is not, or ``--all`` would go
    through all of it for each artist.
    """
    keys_by_album = defaultdict(dict)
    for track_file in track_files:
        key = realpath_key(track_file["path"])
        keys_by_album[_int_or_none(track_file.get("albumId"))][int(track_file["id"])] = key
    # A row alone does not replace anything: the download behind it may be gone, or two of
    # Lidarr's files may share it, and then it was not written.
    files = Counter(key for keys in keys_by_album.values() for key in keys.values())
    on_disk = {key for key, count in files.items() if count == 1 and os.path.exists(key)}
    mbids_by_file = defaultdict(set)
    for track in tracks:
        mbids_by_file[_int_or_none(track.get("trackFileId"))] |= {
            track.get("foreignRecordingId"),
            track.get("foreignTrackId"),
        }

    conn = connect(config.db_path)
    try:
        # Held from the first read: a tagger that takes a row over drops its marker,
        # and must not do that between the read and the delete.
        conn.execute("BEGIN IMMEDIATE")
        check_schema_version(conn)  # never delete from a store schema we don't understand (#545)
        superseded = {}  # one row can be found under two albums, or two ids
        for album_id, album in albums_by_id.items():
            keys = keys_by_album[album_id]
            rows = track_ids_for_paths(conn, list(keys.values()))
            current = set(rows.values())
            present = set()
            mbid = album.get("foreignAlbumId")
            for file_id, key in keys.items():
                if key in rows and key in on_disk:
                    present |= mbids_by_file[file_id] & _tracks_written(conn, rows[key], mbid)
            for track_id, path in rows_before.get(mbid, {}).items():
                if (
                    track_id not in current
                    and _still_written_for(conn, track_id, path, mbid)
                    and _all_replaced(conn, track_id, present)
                ):
                    superseded[track_id] = path
        deleted = delete_tracks(conn, sorted(superseded))
        conn.commit()
        for track_id in sorted(superseded):
            # stderr, which escapes a path that is not valid UTF-8; stdout raises.
            warning_printer(
                f"musefs-lidarr-sync: removed store row for {path_value(superseded[track_id])}: "
                "Lidarr has another file for it now",
                file=sys.stderr,
            )
        return deleted
    except Exception:
        conn.rollback()
        raise
    finally:
        conn.close()


def prune_deleted(*, config: SyncConfig, event: LidarrEvent) -> int:
    """Delete store rows for a Lidarr album/artist deletion, mapped by MusicBrainz id.

    Lidarr never touches the backing files (it only unlinks its own symlink
    tree), so this is intent-based, not existence-based: rows are removed by
    matching the stored ``musicbrainz_releasegroupid`` / ``musicbrainz_artistid`` tag
    against the id Lidarr reports in the delete event. Returns the count deleted.

    Deletion is scoped to rows this plugin actually wrote, identified by the
    ``MANAGED_KEY`` ownership marker (#546): a ``musicbrainz_releasegroupid`` the
    *scanner* seeded from a file's own native tags is an indistinguishable text
    tag, and an unrelated Lidarr delete must not cascade away an unmanaged
    track's metadata.

    The caller guarantees the relevant MBID is present (see ``cli_sync``); an
    album event matches ``ALBUM_KEYS``, an artist event
    ``musicbrainz_artistid``.
    """
    if not _has_store(config):
        return 0
    if event.event_type is EventType.ALBUM_DELETED:
        keys, value = ALBUM_KEYS, event.album_mbid
    else:
        keys, value = ("musicbrainz_artistid",), event.artist_mbid

    conn = connect(config.db_path)
    try:
        # Held from the first read: a tagger that takes a row over drops its marker,
        # and must not do that between the read and the delete.
        conn.execute("BEGIN IMMEDIATE")
        check_schema_version(conn)  # never delete from a store schema we don't understand (#545)
        managed = set(track_ids_by_tag(conn, MANAGED_KEY, MANAGED_VALUE))
        matched = {tid for key in keys for tid in track_ids_by_tag(conn, key, value)}
        deleted = delete_tracks(conn, sorted(matched & managed))
        conn.commit()
        return deleted
    except Exception:
        conn.rollback()
        raise
    finally:
        conn.close()


def _int_or_none(value) -> int | None:
    try:
        return int(value)
    except (TypeError, ValueError):
        return None


def _dedupe_ints(values) -> list[int]:
    seen = set()
    out = []
    for value in values:
        ident = _int_or_none(value)
        if ident is None or ident in seen:
            continue
        seen.add(ident)
        out.append(ident)
    return out


def _album_ids(track_files: list[dict]) -> list[int]:
    return _dedupe_ints(track_file.get("albumId") for track_file in track_files)


def _artist_ids(track_files: list[dict], *fallback_ids) -> list[int]:
    values = [track_file.get("artistId") for track_file in track_files]
    values.extend(fallback_ids)
    return _dedupe_ints(values)


def _album_artist_id(album: dict) -> int | None:
    artist = album.get("artist") or {}
    return _int_or_none(
        album.get("artistId")
        or album.get("artist_id")
        or artist.get("artistId")
        or artist.get("id")
    )


def collect_event_payloads(*, client, event: LidarrEvent) -> EventPayloads:
    """Fetch the track/album/artist data an event needs from the Lidarr API.

    Scopes the queries by album id when present, else by artist id; raises
    ``ConfigError`` if the event carries neither.
    """
    if event.album_id is not None:
        track_files = client.track_files(album_id=event.album_id)
        tracks = client.tracks(album_id=event.album_id)
        album = client.album(event.album_id)
        album_id = _int_or_none(album.get("id"))
        if album_id is None:
            raise ConfigError("Lidarr album payload is missing an id")
        album_artist_id = _album_artist_id(album)
        artists_by_id = {
            artist_id: client.artist(artist_id)
            for artist_id in _artist_ids(track_files, event.artist_id, album_artist_id)
        }
        albums_by_id = {album_id: album}
        return EventPayloads(
            paths=[track_file["path"] for track_file in track_files],
            track_files=track_files,
            tracks=tracks,
            albums_by_id=albums_by_id,
            artists_by_id=artists_by_id,
            art_by_album_id=_collect_album_art(client, albums_by_id),
        )
    if event.artist_id is not None:
        track_files = client.track_files(artist_id=event.artist_id)
        tracks = client.tracks(artist_id=event.artist_id)
        track_files, albums_by_id = _with_albums(client, track_files)
        artists_by_id = {
            artist_id: client.artist(artist_id)
            for artist_id in _artist_ids(track_files, event.artist_id)
        }
        return EventPayloads(
            paths=[track_file["path"] for track_file in track_files],
            track_files=track_files,
            tracks=tracks,
            albums_by_id=albums_by_id,
            artists_by_id=artists_by_id,
            art_by_album_id=_collect_album_art(client, albums_by_id),
        )
    raise ConfigError("Lidarr event must include Lidarr_Artist_Id or Lidarr_Album_Id")


def _with_albums(client, track_files: list[dict]) -> tuple[list[dict], dict[int, dict]]:
    """The albums of an artist's files by id, and the files without those of an album that
    Lidarr no longer has. One can be deleted between two answers, and has an event of its
    own, which must not cost the others their sync."""
    albums_by_id, gone = {}, set()
    for album_id in _album_ids(track_files):
        try:
            albums_by_id[album_id] = client.album(album_id)
        except LidarrApiError as exc:
            if not exc.gone:
                raise
            print(
                f"musefs-lidarr-sync: skipped album {album_id}: it is no longer in Lidarr",
                file=sys.stderr,
            )
            gone.add(album_id)
    kept = [file for file in track_files if _int_or_none(file.get("albumId")) not in gone]
    return kept, albums_by_id


def collect_artist_payloads(*, client, artist_id: int) -> EventPayloads:
    """Fetch all the data of one artist, for its turn in ``--all``."""
    artist = client.artist(artist_id)
    track_files, albums_by_id = _with_albums(client, client.track_files(artist_id=artist_id))
    return EventPayloads(
        paths=[track_file["path"] for track_file in track_files],
        track_files=track_files,
        tracks=client.tracks(artist_id=artist_id),
        albums_by_id=albums_by_id,
        artists_by_id={artist_id: artist},
        art_by_album_id=_collect_album_art(client, albums_by_id),
    )


def sync_event_with_payloads(
    *,
    config: SyncConfig,
    rows_before: dict[str, dict[int, bytes]],
    event: LidarrEvent,
    track_files: list[dict],
    tracks: list[dict],
    albums_by_id: dict[int, dict],
    artists_by_id: dict[int, dict],
    art_by_album_id: dict[int, ArtImage] | None = None,
    scanner=run_scan,
) -> SyncStats:
    """Scan, write tags, then prune what a rename or an upgrade left behind, for one
    event; return its stats."""
    scan_if_enabled(config=config, paths=event.paths, runner=scanner)
    if not _has_store(config):
        if config.autoscan:  # none of the files is there, which the scan has said
            return SyncStats(skipped=len(event.paths))
        raise ConfigError(
            f"there is no store at {config.db_path!a}; run `musefs scan` first, or leave "
            "MUSEFS_LIDARR_AUTOSCAN on"
        )
    stats = sync_records(
        config=config,
        event=event,
        track_files=track_files,
        tracks=tracks,
        albums_by_id=albums_by_id,
        artists_by_id=artists_by_id,
        art_by_album_id=art_by_album_id,
    )
    sync_rename_prune(config=config, previous_paths=event.previous_paths)
    prune_superseded(
        config=config,
        rows_before=rows_before,
        track_files=track_files,
        tracks=tracks,
        albums_by_id=albums_by_id,
    )
    return stats
