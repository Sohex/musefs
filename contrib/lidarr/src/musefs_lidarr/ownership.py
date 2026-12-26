"""Whose tags a track has: this plugin's, or those of another tool that came after it."""

from __future__ import annotations

import contextlib
import hashlib
import json
import os
import re
import stat
import sys
import tempfile
from collections import Counter
from dataclasses import dataclass, field, replace
from enum import Enum

from musefs_common import (
    MAX_ART_BYTES,
    ScanError,
    TrackTooLarge,
    connect,
    image_dimensions,
    merge_tags,
    path_value,
    replace_tags,
    replace_track_art,
    run_scan,
    tags_for_track,
    track_id_for_path,
)

from .errors import ConfigError
from .mapping import (
    IDS,
    MANAGED_KEY,
    MANAGED_VALUE,
    Use,
    release_groups,
    written_value,
)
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
_WRITTEN = re.compile(r"(\d+) ([0-9a-f]{64}) ([0-9a-f]{64})")

# The tags that a sync writes once for each track of the file.
_PER_TRACK = (
    "title",
    "tracknumber",
    "discnumber",
    "musicbrainz_trackid",
    "musicbrainz_releasetrackid",
)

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


# The digest, the type and the description of a picture, and then what else a row says of it:
# its MIME type, width, height, depth and number of colours.
Picture = tuple[str, int, str, str, "int | None", "int | None", int, int]
_SAID = 3  # where that begins


def _digest(value) -> str:
    return hashlib.sha256(json.dumps(value).encode()).hexdigest()


@dataclass(frozen=True)
class Track:
    """A row as it is now. Its text tags are without the marker."""

    id: int
    path: bytes
    tags: list[tuple[str, str]]
    pictures: list[Picture]
    marked: bool
    written: tuple[int, str, str] | None
    uses: dict[str, Use] = field(default_factory=dict)  # by the id of the album
    noted: bool = False  # whether the marker has them

    def digests(self) -> tuple[str, str]:
        """Of its tags and pictures, and of what it says of the pictures. That is apart, since
        ``musefs`` may change it: where a picture is that of the file, it puts back what the
        file says of it whenever it reads the file again."""
        pictures = [picture[:_SAID] for picture in self.pictures]
        said = [picture[_SAID:] for picture in self.pictures]
        return _digest([self.tags, pictures]), _digest(said)

    @property
    def has_digest(self) -> bool:
        """Whether a sync has noted how it left the row, which none did before 2.0.0."""
        return self.marked and self.written is not None and bool(self.written[1])

    @property
    def as_written(self) -> bool:
        """Whether it is known to be as the last sync left it."""
        return self.has_digest and self.written[1:] == self.digests()

    @property
    def is_unclear(self) -> bool:
        """Whether it takes a look at the file to tell if another tool has changed it."""
        if not self.has_digest:
            return True
        return not self.as_written and self.written[1] == self.digests()[0]

    @property
    def count(self) -> int:
        """How many tracks it stands for. A row from before 2.0.0 does not say, but each
        has a title and a number, also one that Lidarr has no id for."""
        if self.written is not None:
            return self.written[0]
        keys = Counter(key for key, _ in self.tags)
        return max(keys[key] for key in _PER_TRACK)

    def as_used_by(self, album: str) -> Track:
        """The row with the ids that its file has for that album. Its own tags can be those
        of another that uses the file too, or say no album."""
        use = self.uses[album]
        ids = [(name, i) for name, of in zip(IDS, (use.recordings, use.tracks)) for i in of]
        _, *digests = self.written or (0, "", "")
        return replace(self, tags=ids, written=(use.count, *digests))

    def id_lists(self) -> list[Counter]:
        """Its recordings, and its tracks on their release, if there is one for each of its
        tracks. Which is which depends on the version that wrote them."""
        return [ids for ids in ids_in(self.tags) if ids and sum(ids.values()) == self.count]


def _with_uses(track: Track, marks: list[str]) -> Track:
    """With the albums that use its file, as the marker has them. Before 2.0.0 it had none,
    and then it is the one that the tags are of. If they are of none, one without an id
    stands for it, which no sync of another takes away."""
    if not track.marked:
        return track
    uses = [use for use in map(Use.parse, marks) if use]
    noted = bool(uses)
    if not noted:
        artist = next((value for key, value in track.tags if key == "musicbrainz_artistid"), "")
        ids = [tuple(value for key, value in track.tags if key == name) for name in IDS]
        albums = release_groups(track.tags) or [""]
        uses = [Use(album, artist, track.count, *ids) for album in albums]
    return replace(track, uses={use.album: use for use in uses}, noted=noted)


def note_uses(conn, track: Track, uses: dict[str, Use]) -> None:
    """Have the marker of a row that this plugin wrote say which albums use its file."""
    marks = [
        tag.value
        for tag in tags_for_track(conn, track.id)
        if tag.key == MANAGED_KEY and tag.value_blob is None
    ]
    wanted = [mark for mark in marks if not Use.parse(mark)]
    wanted += [uses[album].mark() for album in sorted(uses)]
    if track.marked and wanted != marks:
        try:
            merge_tags(conn, track.id, [(MANAGED_KEY, mark) for mark in wanted], [])
        except TrackTooLarge as exc:  # which is no reason to leave the others
            print(
                f"musefs-lidarr-sync: could not note which albums use {path_value(track.path)}: "
                f"{exc}",
                file=sys.stderr,
            )


def read_track(conn, track_id: int) -> Track | None:
    row = conn.execute("SELECT backing_path FROM tracks WHERE id = ?", (track_id,)).fetchone()
    if row is None:
        return None
    text = [tag for tag in tags_for_track(conn, track_id) if tag.value_blob is None]
    marks = [tag.value for tag in text if tag.key == MANAGED_KEY]
    written = next((match for match in map(_WRITTEN.fullmatch, marks) if match), None)
    pictures = conn.execute(
        "SELECT sha256, picture_type, description, mime, width, height, depth, colors "
        "FROM track_art JOIN art ON art.id = art_id WHERE track_id = ? ORDER BY ordinal",
        (track_id,),
    )
    track = Track(
        id=track_id,
        path=row[0],
        tags=canonical((tag.key, tag.value) for tag in text),
        pictures=list(pictures),
        marked=MANAGED_VALUE in marks,
        written=(int(written[1]), written[2], written[3]) if written else None,
    )
    return _with_uses(track, marks)


def note_written(conn, track_id: int) -> None:
    """Put the digest of the row as it is now in the place that its record kept for it."""
    track = read_track(conn, track_id)
    conn.execute(
        "UPDATE tags SET value = ? WHERE track_id = ? AND key = ? AND value = ?",
        (
            written_value(track.count, *track.digests()),
            track_id,
            MANAGED_KEY,
            written_value(track.count),
        ),
    )


def ids_in(pairs) -> list[Counter]:
    """The recordings, and the tracks on their release, each with how often it is there."""
    return [Counter(value for key, value in pairs if key == name) for name in IDS]


def sum_ids(pairs) -> Counter:
    """Both together, for where it does not matter which is which."""
    return sum(ids_in(pairs), Counter())


def pictures_of(record) -> list[Picture]:
    """The pictures that a sync writes for the record, as :class:`Track` has them."""
    return [
        (
            hashlib.sha256(image.data).hexdigest(),
            image.picture_type,
            image.description,
            image.mime,
            *(image_dimensions(image.data) or (None, None)),
            0,
            0,
        )
        for image in record.art or []
        if len(image.data) <= MAX_ART_BYTES
    ]


def _without_dimensions(pictures: list[Picture]) -> list[Picture]:
    """As a sync before 2.0.0 wrote them."""
    return [(*picture[:4], None, None, 0, 0) for picture in pictures]


def _without_colours(pictures: list[Picture]) -> list[Picture]:
    """As a scan before 2.0.0 stored them, for a row that was not revalidated since."""
    return [(*picture[:6], 0, 0) for picture in pictures]


def untouched(track: Track, record, fresh: Track | None) -> bool:
    """Whether a row without a digest is as a scan of its file leaves it, or as this plugin
    did: its text and its pictures are each those of ``fresh``, which is what a scan makes
    of the file, or those that Lidarr has, now or in the layout from before 2.0.0."""
    texts = [canonical(record.pairs), as_before_2_0_0(record.pairs)]
    pictures = []
    if of_lidarr := pictures_of(record):
        pictures += [of_lidarr, _without_dimensions(of_lidarr)]
    if fresh is not None:
        texts.append(fresh.tags)
        pictures += [fresh.pictures, _without_colours(fresh.pictures)]
    return track.tags in texts and track.pictures in pictures


def is_ours(track: Track, record, fresh: Track | None) -> bool:
    """Whether nobody has changed what this plugin or ``musefs`` put on the row, so that it
    may go or get ``record``."""
    if not track.has_digest:
        return untouched(track, record, fresh)
    if track.as_written or not track.is_unclear:
        return track.as_written
    return set(track.pictures) <= {*pictures_of(record), *(fresh.pictures if fresh else [])}


def why_kept(track: Track, record, fresh: Track | None) -> str | None:
    """Why a sync leaves the row alone, or None if it may write ``record`` to it."""
    if is_ours(track, record, fresh):
        return None
    if track.has_digest:
        return MAYBE_CHANGED if track.is_unclear and fresh is None else CHANGED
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
        "SELECT art_id, picture_type, description, mime, width, height, depth, colors "
        "FROM track_art WHERE track_id = ? ORDER BY ordinal",
        (old.id,),
    ).fetchall()
    # None as well, which can be what the other tool wanted.
    replace_track_art(conn, new_id, [picture[:6] for picture in pictures])
    conn.executemany(
        "UPDATE track_art SET depth = ?, colors = ? WHERE track_id = ? AND ordinal = ?",
        [(*picture[6:], new_id, ordinal) for ordinal, picture in enumerate(pictures)],
    )
