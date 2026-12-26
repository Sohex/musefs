# GENERATED from python-musefs/src/musefs_common/sync.py — do not edit.
# Run contrib/python-musefs/vendor_to_picard.py after changing the library.
#
from __future__ import annotations

import sqlite3
from dataclasses import dataclass, field

from .constants import MAX_ART_BYTES
from .store import (
    _check_opens,
    _merge_tags,
    _replace_tags,
    _replace_track_art,
    _savepoint,
    image_dimensions,
    track_id_for_path,
    upsert_art,
)


@dataclass(frozen=True)
class ArtImage:
    """One embedded picture to sync: raw bytes, mime, ID3/FLAC picture type
    (3 = front cover), and free-text description."""

    data: bytes
    mime: str
    picture_type: int = 3
    description: str = ""


@dataclass
class Record:
    """One file's sync inputs: the realpath key, the (key, value) tag pairs, and
    pre-resolved art as a list of ``ArtImage``s (``None``/empty list = no art
    from the host)."""

    key: str
    pairs: list = field(default_factory=list)
    art: object = None  # list[ArtImage] | None
    delete_keys: object = None  # list[str] of keys to clear without rewrite (merge mode)


@dataclass
class SyncStats:
    synced: int = 0
    skipped: int = 0  # path had no matching track row
    art_linked: int = 0
    skipped_art: int = 0  # art over the size cap (or, in the beets adapter, unreadable)
    skipped_invalid: int = 0  # record the store refuses, or the mount could not open
    invalid: list = field(default_factory=list)  # (record key, sqlite error message)

    def add(self, other):
        """Count what ``other`` counted as well."""
        for name in vars(self):
            setattr(self, name, getattr(self, name) + getattr(other, name))

    def summary(self):
        return (
            f"synced={self.synced} skipped={self.skipped} "
            f"art_linked={self.art_linked} skipped_art={self.skipped_art} "
            f"skipped_invalid={self.skipped_invalid}"
        )


class _DryRun(Exception):  # noqa: N818
    """Undoes a dry run's writes, once the store has accepted them."""


def sync_one(conn, record, stats, *, dry_run=False, merge=False):
    """Sync one ``Record`` into the DB, mutating ``stats``. Caller owns the
    transaction. With ``merge=False`` (the default) all plugin-owned text tags are
    replaced; with ``merge=True`` only the keys in ``record.pairs`` and
    ``record.delete_keys`` are touched (see ``merge_tags``). Either way,
    scanner-written binary tags survive. Art is replaced when at least one image is
    within ``MAX_ART_BYTES``; each over-cap image bumps ``skipped_art``, and if
    every provided image is over cap any scan-seeded ``track_art`` is left
    untouched. Each linked picture's width and height come from its own PNG or
    JPEG header (:func:`image_dimensions`), unset where the header gives none.

    A record whose tags or art violate a store CHECK constraint (key/value/mime
    length, ``picture_type`` range, control chars, ...) is rolled back through its
    own savepoint and skipped -- it bumps ``skipped_invalid`` and appends
    ``(record.key, message)`` to ``invalid`` rather than aborting the whole batch
    with an opaque commit-time ``IntegrityError`` (#420). A record whose art
    dedups onto a row holding other bytes is skipped the same way, since
    ``ArtDigestMismatch`` is an ``IntegrityError`` (musefs #724). So is one that would
    leave the track with more than the mount can open (``TrackTooLarge``, musefs #870).

    ``dry_run`` writes the record and rolls it back, so the store judges it as it
    would the real thing. That takes the write lock, which the caller's
    transaction holds until it is rolled back."""
    kept = [img for img in record.art or [] if len(img.data) <= MAX_ART_BYTES]
    will_link_art = bool(kept)

    try:
        with _savepoint(conn, "musefs_sync_one"):
            # Inside, where nothing else can write: a scan that finds the file moved
            # gives its row another path, and these tags are for this one.
            track_id = track_id_for_path(conn, record.key)
            if track_id is None:
                stats.skipped += 1
                return
            stats.skipped_art += len(record.art or []) - len(kept)
            if merge:
                _merge_tags(conn, track_id, record.pairs, record.delete_keys or [])
            else:
                _replace_tags(conn, track_id, record.pairs)
            if will_link_art:
                arts = []
                for img in kept:
                    # The image's own header states its dimensions where it
                    # can; anything unreadable links them unset (#737).
                    width, height = image_dimensions(img.data) or (None, None)
                    arts.append((
                        upsert_art(conn, img.data),
                        img.picture_type,
                        img.description,
                        img.mime,
                        width,
                        height,
                    ))
                _replace_track_art(conn, track_id, arts)
            # Once, for the tags and the pictures together.
            _check_opens(conn, track_id)
            if dry_run:
                raise _DryRun
    except _DryRun:
        pass  # the savepoint has undone it
    except sqlite3.IntegrityError as err:
        stats.skipped_invalid += 1
        stats.invalid.append((record.key, str(err)))
        return

    if will_link_art:
        stats.art_linked += 1
    stats.synced += 1


def sync_files(conn, records, *, dry_run=False, stats=None, merge=False):
    """Sync an iterable of ``Record``s, returning the ``SyncStats``. Pass
    ``stats`` to accumulate into a caller-seeded instance (e.g. beets pre-counts
    unreadable art); otherwise a fresh one is created. Caller owns the
    transaction (commit on success, rollback for dry runs)."""
    if stats is None:
        stats = SyncStats()
    for record in records:
        sync_one(conn, record, stats, dry_run=dry_run, merge=merge)
    return stats
