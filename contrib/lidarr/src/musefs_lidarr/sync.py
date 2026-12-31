from __future__ import annotations

import contextlib
import os
import sqlite3
import sys
from collections import Counter, defaultdict
from collections.abc import Callable, Collection
from contextlib import contextmanager
from dataclasses import dataclass, field, replace

from musefs_common import (
    ArtImage,
    SyncStats,
    check_schema_version,
    connect,
    delete_tracks,
    path_value,
    realpath_key,
    run_scan,
    sniff_mime,
    sync_files,
    track_id_for_path,
    track_ids_by_tag,
    track_ids_for_paths,
)

from .errors import ConfigError, LidarrApiError
from .events import EventType, LidarrEvent
from .import_link import LinkMode, parse_link_mode
from .mapping import (
    ALBUM_KEYS,
    MANAGED_KEY,
    MANAGED_VALUE,
    Use,
    _album_cover_url,
    _track_pairs,
    artist_mbid,
    records_for_paths,
    track_files_by_key,
    uses_of_files,
    written_value,
)
from .ownership import (
    TagMode,
    as_scanned,
    carry_over,
    ids_in,
    is_ours,
    matches_file,
    note_uses,
    note_written,
    parse_tag_mode,
    read_track,
    sum_ids,
    untouched,
    why_kept,
)
from .scanning import scan_present, why_unread


@dataclass(frozen=True)
class SyncConfig:
    """musefs-side sync settings: DB path, link mode, autoscan, scanner binary."""

    db_path: str
    link_mode: LinkMode
    autoscan: bool = True
    musefs_bin: str = "musefs"
    tags: TagMode = TagMode.KEEP


@dataclass
class LidarrStats(SyncStats):
    """``kept`` has the path of each track that was left as another tool has it, and why."""

    kept: list[tuple[str, str]] = field(default_factory=list)
    # The files that were left out, by their real paths. Nothing is to go by those.
    unread: list[str] = field(default_factory=list)

    def summary(self) -> str:
        return f"{super().summary()} kept={len(self.kept)}"


@dataclass(frozen=True)
class EventPayloads:
    """Lidarr API data for an event: paths plus track/album/artist lookups."""

    paths: list[str]
    track_files: list[dict]
    tracks: list[dict]
    albums_by_id: dict[int, dict]
    artists_by_id: dict[int, dict]
    art_by_album_id: dict[int, ArtImage]
    whole_artist: str | None = None  # the MusicBrainz id of the artist, if this is all it has


def _env_bool(value: str | None, *, default: bool) -> bool:
    if value is None:
        return default
    return value.strip().lower() not in {"0", "false", "no", "off"}


def config_from_env(environ: dict[str, str] | None = None) -> SyncConfig:
    """Build a :class:`SyncConfig` from ``MUSEFS_*`` env vars.

    A leading ``~`` in ``MUSEFS_DB`` or ``MUSEFS_BIN`` is the home folder. Raises
    ``ConfigError`` if ``MUSEFS_DB`` is unset.
    """
    env = os.environ if environ is None else environ
    db_path = env.get("MUSEFS_DB")
    if not db_path:
        raise ConfigError("MUSEFS_DB is required")
    return SyncConfig(
        db_path=os.path.expanduser(db_path),
        link_mode=parse_link_mode(env),
        autoscan=_env_bool(env.get("MUSEFS_LIDARR_AUTOSCAN"), default=True),
        musefs_bin=os.path.expanduser(env.get("MUSEFS_BIN") or "musefs"),
        tags=parse_tag_mode(env),
    )


@contextmanager
def _writing(config: SyncConfig):
    """A connection with the write lock held from before the first read: another tool must
    not change a row between what is read of it and what is done with it."""
    conn = connect(config.db_path)
    try:
        conn.execute("BEGIN IMMEDIATE")
        check_schema_version(conn)  # never write to a store schema we don't understand (#545)
        yield conn
        conn.commit()
    except BaseException:
        conn.rollback()
        raise
    finally:
        conn.close()


def scan_if_enabled(
    *, config: SyncConfig, paths: list[str], runner=run_scan, warning_printer=print
) -> set[str]:
    """Run ``musefs scan``, then ``musefs revalidate``, over ``paths`` when autoscan
    is on and paths exist. Return those that it had to leave out, since they are not there
    or cannot be reached.

    ``scan`` adds the files the store does not have and leaves the rest alone, so
    one replaced since it was scanned would fail to open in the mount;
    ``revalidate`` re-probes those. A partial scan (exit 2: some file could not be ingested, the batch still
    committed) is logged and tolerated — the import went through, so writing the
    tags Lidarr has for the files that did land beats writing none (#647).
    """
    named = set()
    if not config.autoscan or not paths:
        return named

    def missing(path, why):
        if path not in named:
            named.add(path)
            warning_printer(f"musefs-lidarr-sync: skipped, {why}: {path!a}", file=sys.stderr)

    for revalidate in (False, True):
        result = scan_present(
            runner,
            config.musefs_bin,
            config.db_path,
            paths,
            revalidate=revalidate,
            on_missing=missing,
        )
        if result is not None and result.partial:
            warning_printer(f"musefs-lidarr-sync: {result.warning()}", file=sys.stderr)
    return named


def _not_as_stored(config: SyncConfig, paths: set[str]) -> list[str]:
    """Those of ``paths`` whose row is not of the file as it is, though it was scanned:
    ``musefs`` could not read it to its end, or not make sense of it. The mount refuses
    those."""
    conn = connect(config.db_path)
    try:
        ids = {path: track_id_for_path(conn, realpath_key(path)) for path in sorted(paths)}
        return [path for path, i in ids.items() if i is not None and not matches_file(conn, i)]
    finally:
        conn.close()


def _has_store(config: SyncConfig) -> bool:
    """Whether a scan has made the store yet. Opening one that is not there would leave an
    empty file in its place."""
    if not os.path.exists(config.db_path):
        return False
    conn = connect(config.db_path)
    try:
        if conn.execute("PRAGMA user_version").fetchone()[0] == 0:
            return False
        check_schema_version(conn)
        return True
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
                f"musefs-lidarr-sync: art fetch failed for album {album_id} "
                f"({album.get('title')}): {exc}",
                file=sys.stderr,
            )
            continue
        art_by_album_id[album_id] = ArtImage(data=data, mime=sniff_mime(data, url))
    return art_by_album_id


def _log_kept(kept, *, warning_printer) -> None:
    by_reason = defaultdict(list)
    for path, why in kept:
        by_reason[why].append(path)
    for why, paths in by_reason.items():
        more = f" and {len(paths) - 1} more" if len(paths) > 1 else ""
        warning_printer(
            f"musefs-lidarr-sync: left the tags of {paths[0]}{more} as they are, since {why} "
            "them. With MUSEFS_LIDARR_TAGS=replace a sync writes Lidarr's",
            file=sys.stderr,
        )


def sync_records(
    *,
    config: SyncConfig,
    event: LidarrEvent,
    track_files: list[dict],
    tracks: list[dict],
    albums_by_id: dict[int, dict],
    artists_by_id: dict[int, dict],
    art_by_album_id: dict[int, ArtImage] | None = None,
    unread: Collection[str] = (),
    scanner=run_scan,
    warning_printer=print,
) -> LidarrStats:
    """Map the event's paths to records and write their tags into the store.

    Paths with no matching track row (e.g. unscanned) are skipped and counted;
    the write runs in a single transaction that rolls back on error.

    A track that another tool has changed is left as it is, unless ``config.tags`` says to
    replace its tags.

    ``unread`` are the real paths of files that ``musefs`` could not read. The event is not
    about those, and of their rows only which albums use them is noted.
    """
    files_by_key = track_files_by_key(track_files)
    records, skipped_paths = records_for_paths(
        paths=event.paths,
        files_by_key=files_by_key,
        track_files=track_files,
        tracks=tracks,
        albums_by_id=albums_by_id,
        artists_by_id=artists_by_id,
        art_by_album_id=art_by_album_id,
    )
    _log_skipped(skipped_paths, warning_printer=warning_printer)
    uses = uses_of_files(
        files_by_key=files_by_key,
        tracks=tracks,
        albums_by_id=albums_by_id,
        artists_by_id=artists_by_id,
    )
    keep = config.tags is TagMode.KEEP
    scanned = _as_scanned(config, records, scanner)

    stats = LidarrStats(skipped=len(skipped_paths))
    with _writing(config) as conn:
        # Those of the other albums too, which can still use the file. It is up to their own
        # syncs to say that they do not.
        for path, track_id in track_ids_for_paths(conn, list(uses)).items():
            row = read_track(conn, track_id)
            if path in unread:
                uses[path] = _uses_of_unread(row, uses[path])
                continue
            for album, use in row.uses.items():
                if not any(now.is_same_album(use) for now in uses[path].values()):
                    uses[path][album] = use
        to_write = []
        for record in records:
            track_id = track_id_for_path(conn, record.key)
            if track_id is None:
                stats.skipped += 1
                warning_printer(
                    (
                        "musefs-lidarr-sync: skipped "
                        f"{record.key}: no matching musefs track row after scan"
                    ),
                    file=sys.stderr,
                )
                continue
            if keep:
                why = why_kept(read_track(conn, track_id), record, scanned.get(record.key))
                if why is not None:
                    stats.kept.append((record.key, why))
                    continue
            marks = [(MANAGED_KEY, use.mark()) for _, use in sorted(uses[record.key].items())]
            to_write.append(replace(record, pairs=record.pairs + marks))

        sync_files(conn, to_write, stats=stats)
        refused = {key for key, _ in stats.invalid}
        for record in to_write:
            if record.key not in refused:
                note_written(conn, track_id_for_path(conn, record.key))
        for path, track_id in track_ids_for_paths(conn, list(uses)).items():
            note_uses(conn, read_track(conn, track_id), uses[path])
    _log_invalid(stats.invalid, warning_printer=warning_printer)
    _log_kept(stats.kept, warning_printer=warning_printer)
    return stats


def _uses_of_unread(row, now: dict[str, Use]) -> dict[str, Use]:
    """What to note of the albums that use a file that could not be read. The tracks that the
    row has for one stay with its tags, which are not written either. One that is new is
    added, for the row not to go with the others. A row from before 2.0.0 has the album that
    its tags are of, and is left as it is while that is the only one."""
    noted = {
        album: replace(use, left=use.left and not any(map(use.is_same_album, now.values())))
        for album, use in row.uses.items()
    }
    new = {
        album: use
        for album, use in now.items()
        if not any(map(use.is_same_album, row.uses.values()))
    }
    return noted | new if row.noted or new else {}


def _as_scanned(config: SyncConfig, records, scanner) -> dict:
    """What a scan puts on those files whose rows do not tell if they were changed, and are
    not already as Lidarr would have them. A new row is among them: another tool can have changed it
    between the scan that made it and now."""
    if config.tags is TagMode.REPLACE:
        return {}
    unclear = []
    conn = connect(config.db_path)
    try:
        check_schema_version(conn)
        ids = track_ids_for_paths(conn, [record.key for record in records])
        for record in records:
            if record.key not in ids:
                continue
            track = read_track(conn, ids[record.key])
            if track is not None and track.is_unclear and not is_ours(track, record, None):
                unclear.append(record.key)
    finally:
        conn.close()
    return as_scanned(config.musefs_bin, unclear, runner=scanner)


def _is_gone(path: str, *, warning_printer) -> bool:
    # Not what a link leads to: that can be on a drive that is not there.
    try:
        os.lstat(path)
    except FileNotFoundError:
        return True
    except OSError as exc:
        warning_printer(
            f"musefs-lidarr-sync: kept store row for {path}: cannot stat it ({exc})",
            file=sys.stderr,
        )
    return False


def _tracks_of(album_id: int | None, tracks: list[dict]) -> list[dict]:
    """Lidarr's tracks of the album, those without a file among them."""
    return [track for track in tracks if _int_or_none(track.get("albumId")) in (None, album_id)]


def _ids_to_go_by(old, tracks: list[dict]) -> tuple[bool, list[Counter]]:
    """The ids to find the tracks of ``old`` by among Lidarr's ``tracks``, and whether they
    are exact. That is the track on its release, as long as Lidarr has the album as that
    release. If not, it is the recording, which one album can have on several tracks."""
    lists = old.id_lists()
    on_release = {track.get("foreignTrackId") for track in tracks}
    exact = [ids for ids in lists if on_release & set(ids)]
    return bool(exact), exact or lists


def _ids_of(tracks: list[dict]) -> Counter:
    return sum((sum_ids(_track_pairs(track)) for track in tracks), Counter())


def _is_replaced(old, usable, tracks: list[dict]) -> bool:
    """Whether every track of ``old`` is on one of the ``usable`` files. Lidarr's tracks with
    the same recording all have to be, or the one that is not may be the one."""
    there = sum((sum_ids(record.pairs) for record in usable.values()), Counter())
    every = _ids_of(tracks)
    return any(
        all(there[ident] >= max(count, every[ident]) for ident, count in ids.items())
        for ids in _ids_to_go_by(old, tracks)[1]
    )


def _has_same_tracks(old, record, tracks: list[dict]) -> bool:
    """Whether the file of ``record`` has the very tracks that ``old`` stands for, and none
    besides, for which Lidarr may have no id."""
    exact, lists = _ids_to_go_by(old, tracks)
    every = _ids_of(tracks)
    return (MANAGED_KEY, written_value(old.count)) in record.pairs and any(
        ids in ids_in(record.pairs) and (exact or all(every[i] <= n for i, n in ids.items()))
        for ids in lists
    )


def _hand_over(conn, old, heir_id: int | None, *, warning_printer) -> bool:
    """Give the tags of the row ``old``, which another tool has changed, to the row that
    takes its place. Without one that this plugin wrote and nobody has changed, or if the
    store refuses them there, the old row has to stay."""
    path = path_value(old.path)
    heir = None if heir_id is None else read_track(conn, heir_id)
    if heir is not None and heir.as_written:
        conn.execute("SAVEPOINT hand_over")
        try:
            carry_over(conn, old, heir.id)
            note_uses(conn, read_track(conn, heir.id), heir.uses)
        except sqlite3.IntegrityError as exc:
            conn.execute("ROLLBACK TO hand_over")
            why = f"the store does not take them for {path_value(heir.path)}: {exc}"
        else:
            warning_printer(
                f"musefs-lidarr-sync: {path_value(heir.path)} has the tags of {path} now, "
                "which another tool had changed",
                file=sys.stderr,
            )
            return True
        finally:
            conn.execute("RELEASE hand_over")
    else:
        why = "there is no one track of Lidarr's to give them to"
    warning_printer(
        f"musefs-lidarr-sync: kept store row for {path}, though Lidarr has another file for "
        f"it now. Another tool may have changed its tags, and {why}. With "
        "MUSEFS_LIDARR_TAGS=replace a sync removes it",
        file=sys.stderr,
    )
    return False


def sync_rename_prune(
    *,
    config: SyncConfig,
    event: LidarrEvent,
    stats: LidarrStats,
    track_files: list[dict],
    tracks: list[dict],
    albums_by_id: dict[int, dict],
    artists_by_id: dict[int, dict],
    art_by_album_id: dict[int, ArtImage] | None = None,
    scanner=run_scan,
    warning_printer=print,
) -> int:
    """Delete the rows of a rename's old paths; return how many.

    A row goes when this plugin wrote it, its file is gone, and the file's new path has a
    row of the same track that the mount can open. If another tool has changed its tags,
    that row gets them.
    A scan that recognised the file has moved the row itself, and there is nothing to do.

    No-op in symlink mode (the backing path is the unchanged real file). A path
    that cannot be stat'd keeps its row and is logged, so a rename that pruned
    nothing because the mount was unreachable is not silent (#692).
    """
    if config.link_mode is LinkMode.SYMLINK or not event.previous_paths:
        return 0
    if len(event.previous_paths) != len(event.paths):
        warning_printer(
            "musefs-lidarr-sync: the rename has a different number of old and new paths, so "
            "the rows of the old ones are kept",
            file=sys.stderr,
        )
        return 0
    files_by_key = track_files_by_key(track_files)
    records, _ = records_for_paths(
        paths=event.paths,
        files_by_key=files_by_key,
        track_files=track_files,
        tracks=tracks,
        albums_by_id=albums_by_id,
        artists_by_id=artists_by_id,
        art_by_album_id=art_by_album_id,
    )
    by_key = {record.key: record for record in records}
    album_of = _album_of_each(files_by_key)
    moves = [(realpath_key(b), realpath_key(a)) for b, a in zip(event.previous_paths, event.paths)]
    # The file is the same under both names, so a scan of the new one tells what the old
    # row had from it.
    scanned = _scan_unclear(
        config, [(before, after) for before, after in moves if after in by_key], scanner
    )
    superseded = []
    with _writing(config) as conn:
        usable = _usable(conn, records, stats)
        for before, after in moves:
            old_id = track_id_for_path(conn, before)
            new_id = track_id_for_path(conn, after)
            if old_id is None or old_id == new_id:
                continue
            old = read_track(conn, old_id)
            if not old.marked or not _is_gone(
                path_value(old.path), warning_printer=warning_printer
            ):
                continue
            if new_id not in usable:
                continue
            record = by_key[after]
            as_lidarr_has_it = not old.has_digest and untouched(old, record, scanned.get(before))
            same = as_lidarr_has_it or _has_same_tracks(
                old, record, _tracks_of(album_of[after], tracks)
            )
            if not same:
                # Another file can have come to the path while this waited for its turn.
                warning_printer(
                    f"musefs-lidarr-sync: kept store row for {path_value(old.path)}: nothing "
                    f"shows that {after} is the same track",
                    file=sys.stderr,
                )
                continue
            if (
                config.tags is TagMode.REPLACE
                or as_lidarr_has_it
                or is_ours(old, record, scanned.get(before))
                or _hand_over(
                    conn, old, new_id if old.has_digest else None, warning_printer=warning_printer
                )
            ):
                superseded.append(old_id)
        return delete_tracks(conn, superseded)


def _album_of_each(files_by_key: dict[str, list[dict]]) -> dict[str, int | None]:
    """The album of each file, by its real path."""
    return {key: _int_or_none(files[-1].get("albumId")) for key, files in files_by_key.items()}


def _scan_unclear(config: SyncConfig, paths, scanner) -> dict:
    """For each pair of a row's path and a path that its file is at: what a scan puts on the
    file, by the first, if this plugin wrote the row and it does not tell if it was changed."""
    if config.tags is TagMode.REPLACE or not paths:
        return {}
    unclear = {}
    conn = connect(config.db_path)
    try:
        for row_path, file_path in paths:
            track_id = track_id_for_path(conn, row_path)
            track = None if track_id is None else read_track(conn, track_id)
            if track is not None and track.marked and track.is_unclear:
                unclear[row_path] = file_path
    finally:
        conn.close()
    found = as_scanned(config.musefs_bin, sorted(set(unclear.values())), runner=scanner)
    return {row: found[file] for row, file in unclear.items() if file in found}


def _keys(use: Use) -> tuple[str, str]:
    """What ``managed_rows`` has a row under for an album that uses its file."""
    return use.album, f"artist {use.artist}"


def managed_rows(config: SyncConfig) -> dict[str, dict[int, tuple[bytes, int]]]:
    """The rows this plugin has written, by the id of the album each is of, and as
    ``artist …`` by that of the artist if the row notes it, with the path
    and the version of each, for a sync to take before it asks Lidarr anything; see
    ``prune_superseded``."""
    if not _has_store(config):
        return {}
    conn = connect(config.db_path)
    try:
        rows = defaultdict(dict)
        noted = set()
        for mark, track_id, path, version in conn.execute(
            "SELECT tags.value, id, backing_path, content_version FROM tracks "
            "JOIN tags ON tags.track_id = id "
            "JOIN tags AS marker ON marker.track_id = id "
            "WHERE marker.key = ?1 AND marker.value = ?2 AND marker.value_blob IS NULL "
            "AND tags.key = ?1 AND tags.value_blob IS NULL",
            (MANAGED_KEY, MANAGED_VALUE),
        ):
            if use := Use.parse(mark):
                noted.add(track_id)
                for key in _keys(use):
                    rows[key][track_id] = path, version
        for mbid, track_id, path, version in conn.execute(
            "SELECT album.value, id, backing_path, content_version FROM tracks "
            "JOIN tags AS album ON album.track_id = id "
            "JOIN tags AS marker ON marker.track_id = id "
            "WHERE marker.key = ? AND marker.value = ? AND marker.value_blob IS NULL "
            "AND album.key IN (?, ?) AND album.value_blob IS NULL",
            (MANAGED_KEY, MANAGED_VALUE, *ALBUM_KEYS),
        ):
            if track_id not in noted:
                rows[mbid][track_id] = path, version
        return dict(rows)
    finally:
        conn.close()


def _see_again(conn, rows_before, track_ids) -> None:
    """Have ``rows_before`` as ``managed_rows`` would find these rows now. This sync wrote to
    them after it asked Lidarr, and ``--all`` goes on to the other artists that use them."""
    for track_id in track_ids:
        path, version = conn.execute(
            "SELECT backing_path, content_version FROM tracks WHERE id = ?", (track_id,)
        ).fetchone()
        for use in read_track(conn, track_id).uses.values():
            for key in _keys(use):
                rows_before.setdefault(key, {})[track_id] = path, version


def _is_as_before(conn, track_id: int, path: bytes, version: int) -> bool:
    """Whether the row is as ``managed_rows`` found it."""
    row = conn.execute(
        "SELECT backing_path, content_version FROM tracks WHERE id = ?", (track_id,)
    ).fetchone()
    return row == (path, version)


def prune_superseded(
    *,
    config: SyncConfig,
    rows_before: dict[str, dict[int, tuple[bytes, int]]],
    stats: LidarrStats,
    track_files: list[dict],
    tracks: list[dict],
    albums_by_id: dict[int, dict],
    artists_by_id: dict[int, dict],
    art_by_album_id: dict[int, ArtImage] | None = None,
    files_of_others: Callable[[set[str]], set[str]] = lambda paths: set(),
    whole_artist: str | None = None,
    scanner=run_scan,
    warning_printer=print,
) -> int:
    """Delete the rows an upgrade left behind; return how many (#829).

    In symlink mode the store is keyed by the download, so an upgrade gets a row
    of its own and the old one stays, and the mount shows the track twice. Lidarr
    does not say what it replaced, but ``track_files`` is every file it has for
    each album here (``whole_artist`` says that these are all that one has), so a row goes when
    all of this holds:

    - this plugin wrote it (``MANAGED_KEY``), for one of these albums, and the marker has no
      other album that uses its file. If it has, only this album is taken from there (#887);
    - its path is not one of the files Lidarr has, for any of them, and not one of those that
      ``files_of_others`` says others have. It is asked only if a row may go;
    - every track on it is on one of those files, whose rows have Lidarr's tags, or those
      of another tool, and which the mount can open.

    The last part is what keeps a library tree that is not there from looking like
    an upgrade of everything, and a download that musefs refuses from replacing one it
    serves (#846). Files are never touched.

    If another tool has changed the tags of the row, they go to the one that takes its
    place, and if that is not one single row, it stays (#856).

    Only rows in ``rows_before`` go: those ``managed_rows`` found before the
    payloads were fetched, as they were then. Another sync may have run since, as ``--all``
    lets them do between two artists, and a row it wrote can be for a file these are too old
    to list. Each is looked up again here. The store as a whole is not, or ``--all`` would go
    through all of it for each artist.
    """
    if whole_artist:
        _note_albums_without_files(config, rows_before, whole_artist, albums_by_id)
    files_by_key = track_files_by_key(track_files)
    album_of = _album_of_each(files_by_key)
    before = {
        album_id: rows_before.get(album.get("foreignAlbumId"), {})
        for album_id, album in albums_by_id.items()
    }
    # Those that the album has no more. Another here can have them.
    gone = {
        album_id: {
            track_id: seen
            for track_id, seen in rows.items()
            if album_id not in _albums_of(files_by_key.get(path_value(seen[0]), []))
        }
        for album_id, rows in before.items()
    }
    paths = {path_value(path) for rows in gone.values() for path, _ in rows.values()}
    if not paths:
        return 0  # as nearly always, and what follows looks at every file
    shared = paths & set(album_of)
    paths -= shared
    elsewhere = files_of_others(paths) if paths else set()
    paths -= elsewhere
    # From all the files at once: two albums can share one, and then it is of neither.
    records, _ = records_for_paths(
        paths=[track_file["path"] for track_file in track_files],
        track_files=track_files,
        tracks=tracks,
        albums_by_id=albums_by_id,
        artists_by_id=artists_by_id,
        art_by_album_id=art_by_album_id,
        files_by_key=files_by_key,
    )
    scanned = _scan_unclear(config, [(path, path) for path in sorted(paths)], scanner)

    superseded = {}  # one row can be found under two albums
    with _writing(config) as conn:
        # What Lidarr has the file for, noted or not.
        held = set(track_ids_for_paths(conn, [*shared, *elsewhere]).values())
        all_usable = _usable(conn, records, stats)
        as_before = {
            track_id
            for rows in gone.values()
            for track_id, seen in rows.items()
            if _is_as_before(conn, track_id, *seen)
        }
        # That it has a file no more is noted of each album first, whether or not another
        # took its place: what goes along with an upgrade depends on who still has it.
        for album_id, rows in gone.items():
            _note_left(conn, rows.keys() & as_before, albums_by_id[album_id].get("foreignAlbumId"))
        for album_id, rows in gone.items():
            album = albums_by_id[album_id].get("foreignAlbumId")
            found = [read_track(conn, track_id) for track_id in rows if track_id in as_before]
            left_behind = [
                row.as_used_by(album) if row.noted else row
                for row in found
                if row.marked and (not row.noted or album in row.uses)
            ]
            usable = {i: r for i, r in all_usable.items() if album_of[r.key] == album_id}
            its_tracks = _tracks_of(album_id, tracks)
            for old in left_behind:
                if old.id in superseded or not _is_replaced(old, usable, its_tracks):
                    continue
                row = read_track(conn, old.id)
                rest = {other: use for other, use in row.uses.items() if other != album}
                if old.id in held or not all(use.left for use in rest.values()):
                    if row.noted and rest:
                        _keep_for(conn, row, rest, warning_printer)
                    continue
                fresh = scanned.get(path_value(old.path))
                ours = config.tags is TagMode.REPLACE or any(
                    is_ours(row, record, fresh) for record in usable.values()
                )
                if not ours:
                    others = [other for other in left_behind if other.id not in held]
                    heir = _heir(old, others, usable, its_tracks)
                    if not _hand_over(conn, old, heir, warning_printer=warning_printer):
                        continue
                if row.noted and rest:
                    # It stays for those that got nothing in its place. What another tool
                    # had changed is on the new one now, and does not go to theirs as well.
                    if not ours:
                        note_written(conn, old.id)
                    _keep_for(conn, row, rest, warning_printer)
                else:
                    superseded[old.id] = old.path
        deleted = delete_tracks(conn, sorted(superseded))
        _see_again(conn, rows_before, as_before - set(superseded))
    for track_id in sorted(superseded):
        # stderr, which escapes a path that is not valid UTF-8; stdout raises.
        warning_printer(
            f"musefs-lidarr-sync: removed store row for {path_value(superseded[track_id])}: "
            "Lidarr has another file for it now",
            file=sys.stderr,
        )
    return deleted


def _albums_of(track_files: list[dict]) -> set[int | None]:
    return {_int_or_none(track_file.get("albumId")) for track_file in track_files}


def _note_left(conn, track_ids, album: str | None) -> None:
    for track_id in track_ids:
        row = read_track(conn, track_id)
        if row.noted and album in row.uses:
            note_uses(conn, row, {**row.uses, album: replace(row.uses[album], left=True)})


def _note_albums_without_files(config, rows_before, artist: str, albums_by_id) -> None:
    """Note that those of the artist's albums that Lidarr has no file for, or that it no
    longer has, use none: they are not among those that a sync of the artist gets."""
    with_files = {album.get("foreignAlbumId") for album in albums_by_id.values()}
    rows = rows_before.get(f"artist {artist}", {})
    if not rows:
        return
    with _writing(config) as conn:
        for track_id, seen in list(rows.items()):
            if not _is_as_before(conn, track_id, *seen):
                continue
            row = read_track(conn, track_id)
            uses = {
                album: replace(use, left=True)
                if use.artist == artist and album not in with_files
                else use
                for album, use in row.uses.items()
            }
            if row.noted and uses != row.uses:
                note_uses(conn, row, uses)
                _see_again(conn, rows_before, [track_id])


def _keep_for(conn, row, rest: dict[str, Use], warning_printer) -> None:
    """Leave the row to those albums, and take the others from its marker."""
    note_uses(conn, row, rest)
    warning_printer(
        f"musefs-lidarr-sync: kept store row for {path_value(row.path)}, which another of "
        "Lidarr's albums has too, or has no other file for. The next sync of that album gives "
        "it its tags, unless another tool has changed them",
        file=sys.stderr,
    )


def _usable(conn, records, stats: LidarrStats) -> dict:
    """The records whose files the mount serves with the tags they are to have, by the id of
    their row. A row alone does not show that: the file can be damaged since, or its tags
    have been refused."""
    refused = {key for key, _ in stats.invalid} | set(stats.unread)
    kept = {path for path, _ in stats.kept}
    usable = {}
    for record in records:
        track_id = track_id_for_path(conn, record.key)
        if track_id is None or record.key in refused or not matches_file(conn, track_id):
            continue
        row = read_track(conn, track_id)
        # Marked as this file, that is, and not as another album's that shares it.
        if record.key in kept:
            groups = {value for key, value in row.tags if key == ALBUM_KEYS[0]}
            groups_now = _release_groups(record)
            in_use = {album for album, use in row.uses.items() if not use.left}
            of_this = not groups or bool(groups & groups_now) or in_use == groups_now
        else:
            groups = {value for key, value in row.tags if key in ALBUM_KEYS}
            of_this = (
                row.marked
                and _release_groups(record) <= groups
                and sum_ids(row.tags) == sum_ids(record.pairs)
            )
        if of_this:
            usable[track_id] = record
    return usable


def _release_groups(record) -> set[str]:
    return {value for key, value in record.pairs if key == ALBUM_KEYS[0]}


def _heir(old, left_behind, usable, tracks: list[dict]) -> int | None:
    """The one row whose file has the very tracks that ``old`` stands for. A row from before
    2.0.0 has none: nothing shows that its tags were changed, only that they may have been,
    and what it has as ids would come with them under the wrong names. Nor has one that has
    only its recording to go by, if another of the rows left behind has that too."""
    if not old.has_digest:
        return None
    exact, lists = _ids_to_go_by(old, tracks)
    if not exact:
        its_own = sum_ids(old.tags)
        for other in left_behind:
            theirs = sum_ids(other.tags)
            # Alike in both ids, it is an older copy of the very same track.
            same = theirs == its_own and len(lists) == 2
            if other.id != old.id and not same and any(ids & theirs for ids in lists):
                return None
    heirs = [i for i, record in usable.items() if _has_same_tracks(old, record, tracks)]
    return heirs[0] if len(heirs) == 1 else None


def prune_deleted(
    *, config: SyncConfig, event: LidarrEvent, files_now: list[dict], warning_printer=print
) -> int:
    """Delete store rows for a Lidarr album/artist deletion, mapped by MusicBrainz id.

    Lidarr has deleted its files, which in symlink mode are only links, so this is
    intent-based, not existence-based: rows are removed by
    matching the stored ``musicbrainz_releasegroupid`` / ``musicbrainz_artistid`` tag
    against the id Lidarr reports in the delete event. Returns the count deleted.

    Deletion is scoped to rows this plugin actually wrote, identified by the
    ``MANAGED_KEY`` ownership marker (#546): a ``musicbrainz_releasegroupid`` the
    *scanner* seeded from a file's own native tags is an indistinguishable text
    tag, and an unrelated Lidarr delete must not cascade away an unmanaged
    track's metadata.

    ``files_now`` are the files that Lidarr has for that album or artist by now: it can have
    been added again while this waited for its turn, and those rows stay. So do those whose
    file another album uses, by the marker (#887).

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

    def is_over(use: Use) -> bool:
        return value == (use.album if keys is ALBUM_KEYS else use.artist)

    with _writing(config) as conn:
        managed = set(track_ids_by_tag(conn, MANAGED_KEY, MANAGED_VALUE))
        matched = {tid for key in keys for tid in track_ids_by_tag(conn, key, value)}
        paths = [realpath_key(track_file["path"]) for track_file in files_now]
        now = set(track_ids_for_paths(conn, paths).values())
        for track_id, mark in conn.execute(
            "SELECT track_id, value FROM tags WHERE key = ? AND value_blob IS NULL",
            (MANAGED_KEY,),
        ).fetchall():
            # The marker is right where the tags have another album or artist by now.
            if (use := Use.parse(mark)) and is_over(use):
                matched.add(track_id)
        gone = []
        for track_id in sorted(matched & managed - now):
            row = read_track(conn, track_id)
            if row.noted and not any(map(is_over, row.uses.values())):
                continue
            rest = {album: use for album, use in row.uses.items() if not is_over(use)}
            if row.noted and rest:
                _keep_for(conn, row, rest, warning_printer)
            else:
                gone.append(track_id)
        return delete_tracks(conn, gone)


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
            whole_artist=artist_mbid(artists_by_id.get(event.artist_id) or {}),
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
        whole_artist=artist_mbid(artist),
    )


def sync_event_with_payloads(
    *,
    config: SyncConfig,
    rows_before: dict[str, dict[int, tuple[bytes, int]]],
    event: LidarrEvent,
    track_files: list[dict],
    tracks: list[dict],
    albums_by_id: dict[int, dict],
    artists_by_id: dict[int, dict],
    art_by_album_id: dict[int, ArtImage] | None = None,
    files_of_others: Callable[[set[str]], set[str]] = lambda paths: set(),
    whole_artist: str | None = None,
    scanner=run_scan,
) -> LidarrStats:
    """Scan, write tags, then prune what a rename or an upgrade left behind, for one
    event; return its stats."""
    missing = scan_if_enabled(config=config, paths=event.paths, runner=scanner)
    if not _has_store(config):
        if config.autoscan:  # none of the files is there, which the scan has said
            return LidarrStats(skipped=len(event.paths))
        raise ConfigError(
            f"there is no store at {config.db_path!a}; run `musefs scan` first, or leave "
            "MUSEFS_LIDARR_AUTOSCAN on"
        )
    payloads = {
        "track_files": track_files,
        "tracks": tracks,
        "albums_by_id": albums_by_id,
        "artists_by_id": artists_by_id,
        "art_by_album_id": art_by_album_id,
    }
    unread = set()
    if config.autoscan:
        for path in _not_as_stored(config, set(event.paths) - missing):
            missing.add(path)
            print(
                f"musefs-lidarr-sync: skipped, musefs could not take it in: {path!a}",
                file=sys.stderr,
            )
        # The rest that Lidarr has for these albums, which this event is not about.
        others = {track_file["path"] for track_file in track_files} - set(event.paths)
        gone = {path for path in others if why_unread(path)}
        unread = missing | gone | set(_not_as_stored(config, others - gone))
    unread = {realpath_key(path) for path in unread}
    stats = sync_records(
        config=config,
        event=replace(event, paths=[path for path in event.paths if path not in missing]),
        unread=unread,
        scanner=scanner,
        **payloads,
    )
    stats.skipped += len(missing)
    stats.unread = sorted(unread)
    sync_rename_prune(config=config, event=event, stats=stats, scanner=scanner, **payloads)
    with contextlib.closing(connect(config.db_path)) as conn:
        paths = [realpath_key(track_file["path"]) for track_file in track_files]
        _see_again(conn, rows_before, track_ids_for_paths(conn, paths).values())
    prune_superseded(
        config=config,
        rows_before=rows_before,
        stats=stats,
        files_of_others=files_of_others,
        whole_artist=whole_artist,
        scanner=scanner,
        **payloads,
    )
    return stats
