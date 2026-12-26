"""Whose tags a track has: this plugin's, or those of another tool that came after it."""

from __future__ import annotations

import contextlib
import hashlib
import json
import os
import re
import stat
import tempfile
from collections import Counter
from dataclasses import dataclass
from enum import Enum

from musefs_common import (
    MAX_ART_BYTES,
    ScanError,
    connect,
    replace_tags,
    replace_track_art,
    run_scan,
    tags_for_track,
    track_id_for_path,
)

from .errors import ConfigError
from .mapping import MANAGED_KEY, MANAGED_VALUE, written_value
from .scanning import scan_present


class TagMode(Enum):
    """What a sync does with a track that another tool has changed since."""

    KEEP = "keep"
    REPLACE = "replace"


def parse_tag_mode(environ: dict[str, str]) -> TagMode:
    raw = environ.get("MUSEFS_LIDARR_TAGS", "keep").strip().lower()
    try:
        return TagMode(raw)
    except ValueError as exc:
        raise ConfigError(f"MUSEFS_LIDARR_TAGS must be 'keep' or 'replace', got {raw!r}") from exc


# What `written_value` makes.
_WRITTEN = re.compile(r"(\d+) ([0-9a-f]{64})")

# The tags that a sync writes once for each track of the file.
_PER_TRACK = (
    "title",
    "tracknumber",
    "discnumber",
    "musicbrainz_trackid",
    "musicbrainz_releasetrackid",
)
_IDS = ("musicbrainz_trackid", "musicbrainz_releasetrackid")

CHANGED = "another tool has changed"
MAYBE_CHANGED = "another tool may have changed"


def canonical(pairs) -> list[tuple[str, str]]:
    """The tags as the store gives them back, without the marker."""
    return sorted(
        ((key, value) for key, value in pairs if key != MANAGED_KEY), key=lambda pair: pair[0]
    )


def as_before_2_0_0(pairs) -> list[tuple[str, str]]:
    """The tags that the plugin wrote for ``pairs`` then, with three ids under other names."""
    names = {
        "musicbrainz_trackid": "musicbrainz_releasetrackid",
        "musicbrainz_releasetrackid": "musicbrainz_trackid",
        "musicbrainz_releasegroupid": "musicbrainz_albumid",
    }
    kept = (pair for pair in pairs if pair[0] != "musicbrainz_albumid")
    return canonical((names.get(key, key), value) for key, value in kept)


@dataclass(frozen=True)
class Track:
    """A row as it is now. Its text tags are without the marker, and its pictures are the
    digest, the type and the description of each: what a sync writes, or a scan changes
    only along with the file."""

    id: int
    path: bytes
    tags: list[tuple[str, str]]
    pictures: list[tuple[str, int, str]]
    marked: bool
    written: tuple[int, str] | None

    def digest(self) -> str:
        return hashlib.sha256(json.dumps([self.tags, self.pictures]).encode()).hexdigest()

    @property
    def has_digest(self) -> bool:
        """Whether a sync has noted how it left the row, which none did before 2.0.0."""
        return self.marked and self.written is not None

    @property
    def as_written(self) -> bool:
        """Whether it is known to be as the last sync left it."""
        return self.has_digest and self.written[1] == self.digest()

    @property
    def count(self) -> int:
        """How many tracks it stands for. A row from before 2.0.0 does not say, but each
        has a title and a number, also one that Lidarr has no id for."""
        if self.written is not None:
            return self.written[0]
        keys = Counter(key for key, _ in self.tags)
        return max(keys[key] for key in _PER_TRACK)

    def id_lists(self) -> list[Counter]:
        """Its recordings, and its tracks on their release, if there is one for each of its
        tracks. Which is which depends on the version that wrote them."""
        return [ids for ids in ids_in(self.tags) if ids and sum(ids.values()) == self.count]


def read_track(conn, track_id: int) -> Track | None:
    row = conn.execute("SELECT backing_path FROM tracks WHERE id = ?", (track_id,)).fetchone()
    if row is None:
        return None
    text = [tag for tag in tags_for_track(conn, track_id) if tag.value_blob is None]
    marks = [tag.value for tag in text if tag.key == MANAGED_KEY]
    written = next((match for match in map(_WRITTEN.fullmatch, marks) if match), None)
    pictures = conn.execute(
        "SELECT sha256, picture_type, description FROM track_art JOIN art ON art.id = art_id "
        "WHERE track_id = ? ORDER BY ordinal",
        (track_id,),
    )
    return Track(
        id=track_id,
        path=row[0],
        tags=canonical((tag.key, tag.value) for tag in text),
        pictures=list(pictures),
        marked=MANAGED_VALUE in marks,
        written=(int(written[1]), written[2]) if written else None,
    )


def note_written(conn, track_id: int) -> None:
    """Put the digest of the row as it is now in the place that its record kept for it."""
    track = read_track(conn, track_id)
    conn.execute(
        "UPDATE tags SET value = ? WHERE track_id = ? AND key = ? AND value = ?",
        (
            written_value(track.count, track.digest()),
            track_id,
            MANAGED_KEY,
            written_value(track.count),
        ),
    )


def ids_in(pairs) -> list[Counter]:
    """The recordings, and the tracks on their release, each with how often it is there."""
    return [Counter(value for key, value in pairs if key == name) for name in _IDS]


def sum_ids(pairs) -> Counter:
    """Both together, for where it does not matter which is which."""
    return sum(ids_in(pairs), Counter())


def pictures_of(record) -> list[tuple[str, int, str]]:
    """The pictures that a sync writes for the record, as :class:`Track` has them."""
    return [
        (hashlib.sha256(image.data).hexdigest(), image.picture_type, image.description)
        for image in record.art or []
        if len(image.data) <= MAX_ART_BYTES
    ]


def untouched(track: Track, record, fresh: Track | None) -> bool:
    """Whether a row without a digest is as a scan of its file leaves it, or as this plugin
    did: its text and its pictures are each those of ``fresh``, which is what a scan makes
    of the file, or those that Lidarr has, now or in the layout from before 2.0.0."""
    texts = [canonical(record.pairs), as_before_2_0_0(record.pairs)]
    pictures = [pictures_of(record)] if pictures_of(record) else []
    if fresh is not None:
        texts.append(fresh.tags)
        pictures.append(fresh.pictures)
    return track.tags in texts and track.pictures in pictures


def why_kept(track: Track, record, fresh: Track | None) -> str | None:
    """Why a sync leaves the row alone, or None if it may write ``record`` to it: nobody has
    changed what this plugin or the scan put there."""
    if track.has_digest:
        return None if track.as_written else CHANGED
    if untouched(track, record, fresh):
        return None
    return MAYBE_CHANGED if track.marked or fresh is None else CHANGED


def as_scanned(binary: str, paths: list[str], *, runner=run_scan) -> dict[str, Track]:
    """What a scan puts on each of the files, from a store that is made for it and thrown
    away. A file that it cannot tell of is left out."""
    found: dict[str, Track] = {}
    if not paths:
        return found
    with tempfile.TemporaryDirectory(prefix="musefs-lidarr-") as folder:
        db_path = os.path.join(folder, "scan.db")
        with contextlib.suppress(ScanError):
            scan_present(runner, binary, db_path, paths)
        if not os.path.exists(db_path):
            return found
        with contextlib.closing(connect(db_path)) as conn:
            for path in paths:
                track_id = track_id_for_path(conn, path)
                if track_id is not None:
                    found[path] = read_track(conn, track_id)
    return found


def matches_file(conn, track_id: int) -> bool:
    """Whether the row is of the file that is at its path now, so that the mount opens it.
    The rule is that of ``BackingStamp::matches_live`` in musefs-core."""
    path, inode, *known = conn.execute(
        "SELECT backing_path, backing_ino, backing_size, backing_mtime_ns, backing_ctime_ns "
        "FROM tracks WHERE id = ?",
        (track_id,),
    ).fetchone()
    try:
        now = os.stat(path)
    except OSError:
        return False
    # The store has the 64 bits of an inode as a signed number, and 0 for one not recorded.
    signed = now.st_ino - (1 << 64) if now.st_ino >> 63 else now.st_ino
    return (
        stat.S_ISREG(now.st_mode)
        and known == [now.st_size, now.st_mtime_ns, now.st_ctime_ns]
        and inode in (0, signed)
    )


def carry_over(conn, old: Track, new_id: int) -> None:
    """Give the row ``new_id`` the text tags and the pictures of ``old``, with the marker
    that says they are not as this plugin wrote them. Raises ``sqlite3.IntegrityError`` if
    the store does not take them."""
    text = [tag for tag in tags_for_track(conn, old.id) if tag.value_blob is None]
    replace_tags(conn, new_id, [(tag.key, tag.value) for tag in text])
    pictures = conn.execute(
        "SELECT art_id, picture_type, description, mime, width, height FROM track_art "
        "WHERE track_id = ? ORDER BY ordinal",
        (old.id,),
    ).fetchall()
    # None as well, which can be what the other tool wanted.
    replace_track_art(conn, new_id, pictures)
