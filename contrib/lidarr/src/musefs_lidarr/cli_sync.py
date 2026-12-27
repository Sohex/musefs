from __future__ import annotations

import argparse
import os
import sqlite3
import sys
from functools import partial
from time import monotonic

from musefs_common import ScanError, SchemaMismatch, realpath_key

from .api import LidarrClient, LidarrConfig, run_preflight
from .errors import ConfigError, LidarrApiError, MusefsLidarrError
from .events import EventType, LidarrEvent, parse_event
from .lock import store_lock
from .sync import (
    LidarrStats,
    collect_artist_payloads,
    collect_event_payloads,
    config_from_env,
    managed_rows,
    prune_deleted,
    sync_event_with_payloads,
)

# What can go wrong with one sync and says so for itself.
SYNC_ERRORS = (MusefsLidarrError, ScanError, SchemaMismatch, sqlite3.Error, OSError)

# `--all` gives up after this many artists in a row that it could not sync: then it is
# Lidarr, the store or `musefs` that does not work.
MAX_FAILED_IN_A_ROW = 3


def _parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(prog="musefs-lidarr-sync")
    parser.add_argument("--doctor", action="store_true", help="check Lidarr settings and exit")
    parser.add_argument("--all", action="store_true", help="sync every known Lidarr track file")
    parser.add_argument("--skip-lidarr-preflight", action="store_true")
    return parser


def _doctor(client) -> int:
    result = run_preflight(client)
    if result.ok:
        print("musefs-lidarr-sync: doctor ok")
        return 0
    for error in result.errors:
        print(f"musefs-lidarr-sync: unsafe Lidarr setting: {error}", file=sys.stderr)
    return 1


def _sync(sync_runner, config, rows_before, event, payloads, **more) -> LidarrStats:
    return sync_runner(
        config=config,
        rows_before=rows_before,
        event=event,
        track_files=payloads.track_files,
        tracks=payloads.tracks,
        albums_by_id=payloads.albums_by_id,
        artists_by_id=payloads.artists_by_id,
        art_by_album_id=payloads.art_by_album_id,
        whole_artist=payloads.whole_artist,
        **more,
    )


def _unclaimed(paths: list[str], artist_id: int, claimed: dict[str, int]) -> list[str]:
    """Those of an artist's paths that are not those of an artist before, too. There is one
    row for both, and it would get the tags of whichever comes last."""
    free = []
    for path in paths:
        first = claimed.setdefault(realpath_key(path), artist_id)
        if first == artist_id:
            free.append(path)
        else:
            print(
                f"musefs-lidarr-sync: skipped {path}: it is a file of artist {first} as well",
                file=sys.stderr,
            )
    return free


class _Files:
    """Which artists Lidarr has each file for, by its real path, for a sync of one not to
    delete the row of another's."""

    def __init__(self, client, artists: list[int]) -> None:
        self.client, self.artists = client, artists
        self.known: dict[str, set[int]] = {}
        self.good_until = 0.0

    def _ask(self) -> None:
        self.known = {}
        for artist_id in self.artists:
            try:
                files = self.client.track_files(artist_id=artist_id)
            except LidarrApiError as exc:
                if not exc.gone:
                    raise
                continue
            for track_file in files:
                self.known.setdefault(realpath_key(track_file["path"]), set()).add(artist_id)

    def of_others(self, artist_id: int, paths: set[str]) -> set[str]:
        """Those of ``paths`` that an artist but this one has. Lidarr can have given one a file
        since it was asked, so all are asked for again once that is ten times as long ago as it
        took: a first ``--all`` can have something to delete for each artist."""
        start = monotonic()
        if start >= self.good_until:
            self._ask()
            end = monotonic()
            self.good_until = end + 10 * (end - start)
        return {path for path in paths if self.known.get(path, set()) - {artist_id}}


def _sync_all(client, config, sync_runner) -> int:
    """Sync every artist, one at a time, and let other syncs in between; return the exit
    code. An artist that fails is named and the others are still synced.

    The list is only for who there is. What Lidarr says of an artist is asked for in the
    artist's turn: another sync can have written something newer by then."""
    total = LidarrStats()
    failed = in_a_row = 0
    claimed: dict[str, int] = {}  # which artist each path was synced for
    rows_before = managed_rows(config)
    artists = [int(artist["id"]) for artist in client.artists() if artist.get("id") is not None]
    files = _Files(client, artists)
    for count, artist_id in enumerate(artists, 1):
        try:
            with store_lock(config.db_path):
                payloads = collect_artist_payloads(client=client, artist_id=artist_id)
                event = LidarrEvent(
                    event_type=EventType.ALBUM_DOWNLOAD,
                    raw_type="ManualAll",
                    paths=_unclaimed(payloads.paths, artist_id, claimed),
                )
                # Also with none to write tags to, to note which files its albums use.
                if payloads.paths or rows_before:
                    others = partial(files.of_others, artist_id)
                    total.add(
                        _sync(
                            sync_runner,
                            config,
                            rows_before,
                            event,
                            payloads,
                            files_of_others=others,
                        )
                    )
            in_a_row = 0
        except SYNC_ERRORS as exc:
            if isinstance(exc, LidarrApiError) and exc.gone:
                print(
                    f"musefs-lidarr-sync: artist {artist_id} is no longer in Lidarr",
                    file=sys.stderr,
                )
                in_a_row = 0
                continue
            failed += 1
            in_a_row += 1
            print(
                f"musefs-lidarr-sync: artist {artist_id} was not synced: {exc}",
                file=sys.stderr,
            )
            if in_a_row == MAX_FAILED_IN_A_ROW:
                print(
                    f"musefs-lidarr-sync: gave up at artist {count} of {len(artists)}",
                    file=sys.stderr,
                )
                break
        if count % 25 == 0:
            print(f"musefs-lidarr-sync: {count} of {len(artists)} artists", flush=True)
    print(f"musefs-lidarr-sync: {total.summary()}")
    if failed:
        print(
            f"musefs-lidarr-sync: {failed} artist(s) failed; run --all again once that is seen to",
            file=sys.stderr,
        )
    return 1 if failed else 0


def run(
    argv: list[str] | None = None,
    environ: dict[str, str] | None = None,
    *,
    client_factory=LidarrClient,
    sync_runner=sync_event_with_payloads,
) -> int:
    """Run the sync CLI; return a process exit code.

    Dispatches on flags (``--doctor``, ``--all``) and otherwise on the Lidarr
    event type, syncing API metadata into the store. Test/unsupported/TrackRetag
    events are no-op successes.
    """
    env = os.environ if environ is None else environ
    args = _parser().parse_args([] if argv is None else argv)
    try:
        if args.doctor:
            config = LidarrConfig.from_env(env)
            if not config.enabled:
                raise ConfigError(
                    "MUSEFS_LIDARR_URL and MUSEFS_LIDARR_API_KEY are required for doctor"
                )
            return _doctor(client_factory(config))

        if args.all:
            config = LidarrConfig.from_env(env)
            if not config.enabled:
                raise ConfigError(
                    "MUSEFS_LIDARR_URL and MUSEFS_LIDARR_API_KEY are required for --all"
                )
            client = client_factory(config)
            sync_config = config_from_env(env)
            if not args.skip_lidarr_preflight:
                doctor_rc = _doctor(client)
                if doctor_rc != 0:
                    return doctor_rc
            return _sync_all(client, sync_config, sync_runner)

        event = parse_event(env)
        if event.event_type is EventType.TEST:
            print("musefs-lidarr-sync: test ok")
            return 0
        if event.event_type is EventType.UNSUPPORTED:
            print(f"musefs-lidarr-sync: unsupported event {event.raw_type!r}; skipping")
            return 0
        if event.event_type is EventType.TRACK_RETAG:
            print(
                "musefs-lidarr-sync: TrackRetag fires after Lidarr writes tags; skipping",
                file=sys.stderr,
            )
            return 0

        if event.event_type in (EventType.ALBUM_DELETED, EventType.ARTIST_DELETED):
            if not event.deleted_files:
                print(
                    "musefs-lidarr-sync: Lidarr did not delete the files, so their tracks stay "
                    "in the store"
                )
                return 0
            mbid = (
                event.album_mbid
                if event.event_type is EventType.ALBUM_DELETED
                else event.artist_mbid
            )
            if not mbid:
                print(
                    "musefs-lidarr-sync: delete event carried no MusicBrainz id; "
                    "cannot prune, leaving rows for the next scan/reconcile",
                    file=sys.stderr,
                )
                return 0
            sync_config = config_from_env(env)
            config = LidarrConfig.from_env(env)
            with store_lock(sync_config.db_path):
                files_now = []
                if config.enabled:
                    client = client_factory(config)
                    files_now = client.files_now(
                        **(
                            {"album_mbid": mbid}
                            if event.event_type is EventType.ALBUM_DELETED
                            else {"artist_mbid": mbid}
                        )
                    )
                pruned = prune_deleted(config=sync_config, event=event, files_now=files_now)
            print(f"musefs-lidarr-sync: pruned {pruned} rows")
            return 0

        config = LidarrConfig.from_env(env)
        if not config.enabled:
            raise ConfigError(
                "MUSEFS_LIDARR_URL and MUSEFS_LIDARR_API_KEY are required for v1 event sync"
            )
        client = client_factory(config)
        sync_config = config_from_env(env)
        if not args.skip_lidarr_preflight:
            doctor_rc = _doctor(client)
            if doctor_rc != 0:
                return doctor_rc

        with store_lock(sync_config.db_path):
            rows_before = managed_rows(sync_config)
            payloads = collect_event_payloads(client=client, event=event)
            stats = _sync(sync_runner, sync_config, rows_before, event, payloads)
        print(f"musefs-lidarr-sync: {stats.summary()}")
        return 0
    except SYNC_ERRORS as exc:
        print(f"musefs-lidarr-sync: {exc}", file=sys.stderr)
        return 1


def main() -> int:
    return run(sys.argv[1:])
