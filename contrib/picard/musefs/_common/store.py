# GENERATED from python-musefs/src/musefs_common/store.py — do not edit.
# Run contrib/python-musefs/vendor_to_picard.py after changing the library.
#
import contextlib
import hashlib
import os
import re
import sqlite3
import stat
import string
import struct
from dataclasses import dataclass

from .constants import (
    EXPECTED_USER_VERSION,
    MAX_ART_ROWS_PER_TRACK,
    MAX_FLAC_COMMENT_BYTES,
    MAX_ID3_TAG_BYTES,
    MAX_TAGS_PER_TRACK,
)
from .errors import (
    ArtDigestMismatch,
    ForeignSideFile,
    LibraryMissing,
    SchemaMismatch,
    TrackTooLarge,
)

# SQLite caps a statement's host parameters (SQLITE_MAX_VARIABLE_NUMBER: 999 on
# the <3.32 floor). Chunk bulk IN-lists below it so large lookups never trip it.
_MAX_SQL_VARS = 900


@dataclass(frozen=True)
class TagRow:
    """One tag row read back from the store: the key, the text value, and the
    raw ``value_blob``. Plugin-owned text tags have ``value_blob is None``;
    scanner-written binary tags have ``value == ""`` and ``value_blob`` bytes."""

    key: str
    value: str
    value_blob: object = None  # bytes | None


# sqlite3.LEGACY_TRANSACTION_CONTROL is 3.12+; it is == -1. Use getattr so this
# module still imports on the 3.8 floor (where the constant does not exist).
_LEGACY = getattr(sqlite3, "LEGACY_TRANSACTION_CONTROL", -1)


def _is_autocommit(conn):
    """True if the connection auto-commits each statement (no caller-owned
    transaction will be committed for us)."""
    ac = getattr(conn, "autocommit", _LEGACY)  # 3.12+ attribute; _LEGACY on <3.12
    if ac is True:
        return True
    if ac is False:
        return False
    return conn.isolation_level is None  # legacy transaction control


def _is_legacy(conn):
    """True if the connection uses legacy transaction control (the <3.12 default
    and the 3.12+ LEGACY_TRANSACTION_CONTROL mode)."""
    return getattr(conn, "autocommit", _LEGACY) == _LEGACY


def _lock_for_writing(conn):
    """Have the open transaction take the write lock now, with a write that changes
    nothing."""
    conn.execute("DELETE FROM tracks WHERE 0")


@contextlib.contextmanager
def _savepoint(conn, name):
    """Make a DELETE+INSERT block atomic regardless of the connection's
    transaction mode. On a caller-managed connection it nests via SAVEPOINT and
    never commits the enclosing transaction; on an autocommit connection the
    outermost call owns a transaction for the block (commit on success, rollback
    on failure). Nested calls only nest -- they never BEGIN or commit -- so a
    sync_one savepoint may wrap these per-function savepoints safely.

    The write lock is held from the start of the block, so nothing else writes between
    what the block reads and what it writes.

    ``name`` must be a hardcoded SQL identifier (it is interpolated into the SQL,
    so never pass caller-controlled text)."""
    autocommit = _is_autocommit(conn)
    owns = not conn.in_transaction  # outermost call: it opens & owns the txn
    # Legacy mode never auto-BEGINs before SAVEPOINT, so a savepoint opened as
    # the first statement of a batch would become the outermost transaction and
    # commit durably on RELEASE. Force a nesting BEGIN there. PEP-249 modes
    # auto-begin before any statement, so they need no nudge.
    if owns and _is_legacy(conn):
        conn.execute("BEGIN")
    conn.execute(f"SAVEPOINT {name}")
    try:
        # A block that began with a read would be refused its first write if another
        # connection committed in between, whatever the busy timeout, and could act on what
        # is no longer so.
        _lock_for_writing(conn)
        yield
    except BaseException:
        try:
            conn.execute(f"ROLLBACK TO {name}")
            conn.execute(f"RELEASE {name}")
            if owns and autocommit:
                conn.rollback()
        except sqlite3.Error:
            pass  # never mask the original exception with a cleanup failure
        raise
    else:
        conn.execute(f"RELEASE {name}")
        if owns and autocommit:
            conn.commit()


# How the files begin that SQLite keeps beside a database.
_WAL_MAGIC = (b"\x37\x7f\x06\x82", b"\x37\x7f\x06\x83")
_JOURNAL_MAGIC = b"\xd9\xd5\x05\xf9\x20\xa1\x63\xd7"


# The files that are not closed again, and whether each may be SQLite's. While one is open, no
# other file gets its inode.
_LEFT_OPEN = {}


def _may_be_sqlites(path, suffix):
    """Whether the file at ``path``, if there is one, is what SQLite left or keeps there.
    The same rules as ``musefs-db/src/side_files.rs``, which has the reasons."""
    try:
        meta = os.lstat(path)
    except FileNotFoundError:
        return True
    except OSError:
        return False  # which leaves open what is there
    if not stat.S_ISREG(meta.st_mode) or meta.st_nlink > 1:
        return False
    if suffix == "-shm":
        # Not opened: closing it would drop the locks this process has on it.
        return meta.st_size == 3 or meta.st_size % 4096 == 0
    if meta.st_size == 0:
        return True  # It could be a new database, so it is not opened either.
    inode = (meta.st_dev, meta.st_ino)
    if inode in _LEFT_OPEN:
        return _LEFT_OPEN[inode]
    try:
        file = os.open(path, os.O_RDONLY)
    except OSError:
        return True  # SQLite cannot open it either, and says so.
    # What is a database, or may be one, stays open: closing it would drop the locks that this
    # process may have on it.
    try:
        head = os.read(file, 32)
    except OSError:
        _LEFT_OPEN[inode] = True
        return True
    if head.startswith(b"SQLite format 3\0"):
        _LEFT_OPEN[inode] = False
        return False
    os.close(file)
    magic, blank = (_WAL_MAGIC, 32) if suffix == "-wal" else (_JOURNAL_MAGIC, 12)
    return head.startswith(magic) or not any(head[:blank])


def _check_side_files(db_path):
    """Raise ``ForeignSideFile`` if opening the DB would destroy a file beside it. Returns
    where it is, for that to be opened: SQLite and the system take ``library.db/`` for
    different things."""
    # SQLite puts them beside the file that a link leads to.
    database = os.path.realpath(os.fsdecode(db_path))
    for suffix in ("-wal", "-shm", "-journal"):
        if not _may_be_sqlites(database + suffix, suffix):
            raise ForeignSideFile(database + suffix)
    return database


def connect(db_path):
    """Open the musefs DB with a busy timeout and foreign keys enabled. Raises
    ``ForeignSideFile`` rather than let SQLite destroy a file that is not its own."""
    if os.fsencode(db_path) != b":memory:":
        # With its folder in front, or some builds of SQLite would take `file:x.db` for a URI.
        db_path = _check_side_files(db_path)
    conn = sqlite3.connect(db_path)
    # 5s busy timeout so a brief write doesn't fail while the FUSE mount reads.
    conn.execute("PRAGMA busy_timeout = 5000")
    conn.execute("PRAGMA foreign_keys = ON")
    return conn


def check_schema_version(conn):
    """Raise ``SchemaMismatch`` unless the DB's ``user_version`` matches the
    version this library targets. Call on an open connection from ``connect``."""
    found = conn.execute("PRAGMA user_version").fetchone()[0]
    if found != EXPECTED_USER_VERSION:
        raise SchemaMismatch(found)


def path_param(key):
    """Encode a ``backing_path`` key for binding.

    The column is a ``BLOB`` from schema v4 on: a filesystem path is bytes, and
    the lossy ``str`` round-trip collapsed two distinct files onto one row.
    SQLite never compares a ``TEXT`` value equal to a ``BLOB``, so a ``str``
    bound as-is matches nothing at all rather than failing — which is why this
    is a helper and not four inline ``.encode()`` calls.

    The library's own type is ``str``, carrying undecodable bytes as surrogates
    the way Python spells an OS path everywhere else. ``os.fsencode`` and
    ``os.fsdecode`` are exact inverses, so the round trip is lossless and — the
    part that matters — injective: two distinct files cannot become one key.
    Using them rather than a hardcoded ``utf-8`` keeps both directions on the
    same codec, so a filesystem encoding that is not UTF-8 cannot split them.
    """
    return os.fsencode(key)


def path_value(raw):
    """Decode a ``backing_path`` read back out. The inverse of `path_param`."""
    return os.fsdecode(bytes(raw) if isinstance(raw, (bytes, bytearray)) else raw)


def track_id_for_path(conn, key):
    """Return the track id whose backing_path equals ``key``, or None."""
    row = conn.execute(
        "SELECT id FROM tracks WHERE backing_path = ?", (path_param(key),)
    ).fetchone()
    return row[0] if row else None


def track_ids_for_paths(conn, keys):
    """Resolve many ``backing_path`` keys to track ids in one pass, returning a
    ``{key: id}`` dict that omits keys with no matching track row. The IN-list is
    chunked under SQLite's host-parameter cap so arbitrarily large lookups work
    (the bulk counterpart to ``track_id_for_path``)."""
    # Deduplicate while preserving first-seen order: a key repeated across chunk
    # boundaries would re-fetch its row in a later chunk and trip the duplicate
    # guard below even on a conformant DB.
    keys = list(dict.fromkeys(keys))
    out = {}
    for start in range(0, len(keys), _MAX_SQL_VARS):
        chunk = keys[start : start + _MAX_SQL_VARS]
        placeholders = ",".join("?" for _ in chunk)
        rows = conn.execute(
            f"SELECT backing_path, id FROM tracks WHERE backing_path IN ({placeholders})",
            [path_param(k) for k in chunk],
        )
        for raw_path, track_id in rows:
            backing_path = path_value(raw_path)
            if backing_path in out:
                # backing_path is UNIQUE in the schema, so a duplicate means a
                # non-conformant DB; collapsing it would silently hide a track
                # from prune (#478). Fail loudly instead.
                raise ValueError(
                    f"duplicate backing_path {backing_path!r} in tracks "
                    f"(ids {out[backing_path]} and {track_id})"
                )
            out[backing_path] = track_id
    return out


def track_ids_by_tag(conn, key, value):
    """Return a list of track ids whose plugin-owned text tag ``(key, value)``
    matches (order unspecified, possibly empty).

    Scoped to text rows (``value_blob IS NULL``); scanner-written binary tags
    never match. The intent-based counterpart to ``prune_missing``'s
    existence-based scoping: used to map a source's "I deleted this album/artist"
    signal back to the rows it tagged.
    """
    rows = conn.execute(
        "SELECT track_id FROM tags WHERE key = ? AND value = ? AND value_blob IS NULL",
        (key, value),
    )
    return [track_id for (track_id,) in rows]


def delete_tracks(conn, track_ids):
    """Unconditionally delete the given track rows; return the count actually
    deleted (an already-gone id contributes 0).

    The intent-based delete: unlike ``prune_missing`` it does not check on-disk
    existence. ``tags`` and ``track_art`` rows cascade away via the schema's
    ``ON DELETE CASCADE`` (``connect`` enables ``foreign_keys = ON``).
    """
    deleted = 0
    for track_id in track_ids:
        deleted += conn.execute("DELETE FROM tracks WHERE id = ?", (track_id,)).rowcount
    return deleted


def tags_for_track(conn, track_id):
    """Read back a track's tag rows as an ordered ``list[TagRow]`` (by key, then
    ordinal). Includes both plugin-owned text tags (``value_blob is None``) and
    scanner-written binary tags (``value == ""``, ``value_blob`` bytes)."""
    rows = conn.execute(
        "SELECT key, value, value_blob FROM tags WHERE track_id = ? ORDER BY key, ordinal",
        (track_id,),
    )
    return [TagRow(key, value, value_blob) for key, value, value_blob in rows]


# What says that a row is still the one that was read: where its file is and what was
# known of it, and its tags, which move ``content_version``.
_AS_READ = (
    "id",
    "backing_path",
    "backing_size",
    "backing_mtime_ns",
    "backing_ctime_ns",
    "backing_ino",
    "content_version",
)


def _rows_to_prune(conn, track_ids):
    """Yield the ``_AS_READ`` columns of the rows a prune should consider:
    every track, or just ``track_ids`` (ids with no row are skipped). A repeated
    id is considered once, in first-seen order, so a caller that passes
    duplicates neither over-counts the prune nor reports one path twice."""
    if track_ids is None:
        yield from conn.execute(f"SELECT {', '.join(_AS_READ)} FROM tracks")
        return
    for track_id in dict.fromkeys(track_ids):
        yield from conn.execute(f"SELECT {', '.join(_AS_READ)} FROM tracks WHERE id=?", (track_id,))


def _delete_as_read(conn, row):
    """Delete one of the ``_rows_to_prune``, unless it has changed since: a scan can have
    pointed it at its moved file, or someone tagged it. Returns how many went."""
    where = " AND ".join(f"{column} = ?" for column in _AS_READ)
    return conn.execute(f"DELETE FROM tracks WHERE {where}", tuple(row)).rowcount


def _backing_is_gone(track_id, path, unreadable):
    """True only if ``path`` is confirmed absent. A link that leads nowhere is not: it can
    lead to a drive that is not there. A path that cannot be stat'd
    for any other reason is not a deletion: the row is kept and, when
    ``unreadable`` is a list, recorded there as ``(track_id, path, message)``."""
    try:
        os.lstat(path)
    except FileNotFoundError:
        return True
    except OSError as exc:
        if unreadable is not None:
            unreadable.append((track_id, path, str(exc)))
    return False


_GONE_TOO = "gone too"


def _is_there(path, links):
    """Whether there is a file at ``path`` itself, and not somewhere that a link leads to
    from there or from a folder above. Stored paths have no links in them, so that would be
    another place, which says nothing of the storage that the file was on. ``links``
    remembers which folders are links."""
    if os.path.islink(path) or not os.path.isfile(path):
        return False
    return _linked_folder(path, links) is None


def _linked_folder(path, links):
    """The highest folder above ``path`` that has become a link, or None."""
    highest = None
    folder = os.path.dirname(path)
    while folder != os.path.dirname(folder):
        if folder not in links:
            links[folder] = os.path.islink(folder)
        if links[folder]:
            highest = folder
        folder = os.path.dirname(folder)
    return highest


def _dotted(paths, links):
    """The files among ``paths`` that are there and the folders they are in, as far as the
    names begin with a dot. That is not only for hidden files: there is music with names
    like ``...And Justice for All``."""
    found = set()
    for path in paths:
        if os.sep + "." not in path or not _is_there(path, links):
            continue
        while path != os.path.dirname(path):
            if os.path.basename(path).startswith("."):
                found.add(path)
            path = os.path.dirname(path)
    return found


def _vanished_folder(path, dotted):
    """``(highest, state, own_is_gone)`` where the folder of ``path`` is missing or
    empty, or cannot be listed, else None. ``highest`` is the highest folder of which
    that holds along with all below it, and ``state`` says which it is.

    A hidden file does not show that the storage is there: macOS leaves a ``.DS_Store``
    in a drive's folder when the drive goes. What is in ``dotted`` is not one."""
    highest = None
    folder = os.path.dirname(path)
    while folder != os.path.dirname(folder):
        try:
            with os.scandir(folder) as entries:
                found = [(entry.name, entry.path) for entry in entries]
            if not all(name.startswith(".") and at not in dotted for name, at in found):
                break
            hidden = " but for hidden files" if found else ""
            state = f"empty{hidden}, as when a drive is not mounted"
        except FileNotFoundError:
            state = _GONE_TOO
        except OSError as exc:
            state = f"there but cannot be listed ({exc.strerror})"
        highest = folder, state
        folder = os.path.dirname(folder)
    if highest is None:
        return None
    return (*highest, _is_absent(os.path.dirname(path)))


def _is_absent(path):
    try:
        os.lstat(path)
    except FileNotFoundError:
        return True
    except OSError:
        pass
    return False


def _kept_with_its_folder(path, dotted, links, folders, recursive, confirm):
    """Why a pass over every track keeps the one at ``path``, whose file is gone, or
    None if it does not. ``folders`` remembers what was found of each folder."""
    own = os.path.dirname(path)
    if own not in folders:
        link = _linked_folder(path, links)
        if link is None:
            folders[own] = _vanished_folder(path, dotted)
        else:
            folders[own] = link, "a link now, and it is not where that leads", _is_absent(own)
    if folders[own] is None:
        return None
    highest, state, own_is_gone = folders[own]
    # An empty folder is what an unmounted drive leaves, and one that cannot be listed
    # has not shown that the storage is there: both take the caller's word for it.
    needs = [
        flag
        for flag, needed, given in (
            ("recursive", own_is_gone, recursive),
            ("confirm", state != _GONE_TOO, confirm),
        )
        if needed and not given
    ]
    if not needs:
        return None
    flags = " and ".join(f"{flag}=True" for flag in needs)
    return f"{highest} is {state}; pass {flags} if it was deleted for good"


def prune_missing(conn, track_ids=None, *, unreadable=None, recursive=False, confirm=False):
    """Delete track rows whose backing file is confirmed gone; return the count.

    "Confirmed" is the whole point: a path counts as missing only when
    ``os.lstat`` raises ``FileNotFoundError``. Every other ``OSError`` -- a
    permission change on a parent directory, a network or removable mount that
    is momentarily unreachable -- means "cannot tell", and the row survives.
    ``ON DELETE CASCADE`` would take that track's plugin-written ``tags`` and
    ``track_art`` rows with it, so a path we merely failed to stat must never
    read as a deletion (#692). ``os.path.exists`` is deliberately not used: it
    collapses "absent" and "cannot stat" into one ``False``. This mirrors
    ``musefs revalidate --prune``, which deletes only on ``ErrorKind::NotFound``.

    When ``track_ids`` is provided, only those tracks are checked and
    potentially pruned. Otherwise, every track in the database is checked.

    A pass over every track that finds some gone and none there deletes nothing and
    raises ``LibraryMissing``, since an unmounted drive's empty mount point reads the same
    way. It also keeps a track whose folder went with it: ``recursive=True`` deletes
    one whose folder is gone, and ``confirm=True`` says the storage has been seen to
    be there, which deletes where only an empty folder is left, or one with nothing but
    hidden files in it, or one that cannot be listed, or a link in its place, or nothing
    at all.
    Tracks named in ``track_ids`` are the caller's to judge.

    Each file is looked at once more with the write lock held, and a row that has
    changed since it was read is kept: tagged, restamped, or pointed at another file. So
    is one with a link in place of a folder above by then, in a pass over every track
    without ``confirm``.
    The next prune sees to it.

    Pass a list as ``unreadable`` to collect ``(track_id, backing_path,
    message)`` for each row kept because its path could not be stat'd; a pass
    that pruned nothing can then tell an intact library from an unreachable one.

    Inside a transaction of the caller's, the write lock is taken at the start and held
    while the files are looked at. Without one, others can write meanwhile.
    """
    if conn.in_transaction:
        # A transaction that began with a read is refused its first write if another
        # connection has committed since, whatever the busy timeout.
        _lock_for_writing(conn)
    rows = list(_rows_to_prune(conn, track_ids))
    gone = [row for row in rows if _backing_is_gone(row[0], path_value(row[1]), unreadable)]
    gone_ids = {row[0] for row in gone}
    others = [path_value(row[1]) for row in rows if row[0] not in gone_ids]
    links = {}
    # What is out of reach, or has something else in its place, does not show that the
    # storage is there.
    there = (path for path in others if _is_there(path, links))
    if track_ids is None and gone and not confirm and next(there, None) is None:
        raise LibraryMissing(len(rows))
    if track_ids is None:
        # After every path was looked at, and with another look after the folder: a
        # drive that comes or goes meanwhile then shows in one or the other.
        dotted = _dotted(others, links)
        folders = {}
        known = []
        for row in gone:
            track_id, path = row[0], path_value(row[1])
            why = _kept_with_its_folder(path, dotted, links, folders, recursive, confirm)
            if why is None:
                if _backing_is_gone(track_id, path, unreadable):
                    known.append(row)
            elif unreadable is not None:
                unreadable.append((track_id, path, why))
        gone = known
    if not gone:
        return 0
    whatever_folder = confirm or track_ids is not None
    # Look again with the write lock held: a file can have come back by now, and a row
    # can have changed.
    with _savepoint(conn, "musefs_prune_missing"):
        return sum(
            _delete_as_read(conn, row)
            for row in gone
            if _backing_is_gone(row[0], path_value(row[1]), unreadable)
            # The folders too: one can have been replaced by a link since.
            and (whatever_folder or _linked_folder(path_value(row[1]), {}) is None)
        )


def _is_flac_key(key):
    """Whether a FLAC can have a comment of this name. Any other is not served in one."""
    return bool(key) and all(" " <= c <= "~" and c != "=" for c in key)


def _check_opens(conn, track_id):
    """Raise ``TrackTooLarge`` if the mount could not open the track as it is now.

    Called after the writes, inside their savepoint, so that what is judged is all that
    the row holds, with the tags that a merge left in place."""

    def one(sql):
        return conn.execute(sql, (track_id,)).fetchone()

    tags = "FROM tags WHERE track_id = ? AND value_blob IS"
    text = one(f"SELECT count(*), total(length(CAST(value AS BLOB))) {tags} NULL")
    binary = one(f"SELECT count(*), total(length(value_blob)) {tags} NOT NULL")
    art = one(
        "SELECT count(*), total(byte_len + length(CAST(mime AS BLOB)) "
        "+ length(CAST(description AS BLOB))) "
        "FROM track_art JOIN art ON art.id = art_id WHERE track_id = ?"
    )
    for what, (count, _), limit in (
        ("tags", text, MAX_TAGS_PER_TRACK),
        ("binary tags", binary, MAX_TAGS_PER_TRACK),
        ("pictures", art, MAX_ART_ROWS_PER_TRACK),
    ):
        if count > limit:
            raise TrackTooLarge(f"{count} {what}, over the {limit} that musefs serves of one file")

    row = one("SELECT format FROM tracks WHERE id = ?")
    fmt = row[0] if row else None
    # An ID3 frame has a header and names of its own. A key is at most 1 KiB, and the same
    # again covers the rest.
    frames = 2048 * (text[0] + binary[0] + art[0])
    if fmt in ("flac", "oggflac") and text[1] + frames > MAX_FLAC_COMMENT_BYTES:
        # Each comment is a length, its name, "=" and the value. The block starts with the
        # name of its writer, "musefs", and a count.
        rows = conn.execute(f"SELECT key, length(CAST(value AS BLOB)) {tags} NULL", (track_id,))
        size = 14 + sum(
            5 + len(VORBIS_NAMES.get(key.lower(), (key,))[0]) + length
            for key, length in rows
            if _is_flac_key(key)
        )
        limit, room = MAX_FLAC_COMMENT_BYTES, "the tags of a FLAC"
    elif fmt in ("mp3", "wav"):
        size = int(text[1] + binary[1] + art[1]) + frames
        limit, room = MAX_ID3_TAG_BYTES, "the tags and pictures of an MP3 or a WAV"
    else:
        return
    if size > limit:
        raise TrackTooLarge(f"{size} bytes, over the {limit} there is room for in {room}")


def replace_tags(conn, track_id, pairs):
    """Replace all tags for a track. Duplicate keys get incrementing ordinals
    (mirroring musefs scan ingest).

    Atomic via an internal savepoint (see ``_savepoint``), so a crash between the
    DELETE and the INSERT can never leave the track's text tags wiped -- safe
    even when called on an autocommit connection. Raises :class:`TrackTooLarge`, and
    writes nothing, if the mount could not open the track with them."""
    with _savepoint(conn, "musefs_replace_tags"):
        _replace_tags(conn, track_id, pairs)
        _check_opens(conn, track_id)


def _replace_tags(conn, track_id, pairs):
    # Scope to the plugin-owned text rows: scanner-written binary tags
    # (value_blob NOT NULL) must survive a sync (#82).
    conn.execute("DELETE FROM tags WHERE track_id = ? AND value_blob IS NULL", (track_id,))
    ordinals = {}
    rows = []
    for key, value in pairs:
        ordinal = ordinals.get(key, 0)
        ordinals[key] = ordinal + 1
        rows.append((track_id, key, value, ordinal))
    conn.executemany(
        "INSERT INTO tags (track_id, key, value, ordinal) VALUES (?, ?, ?, ?)",
        rows,
    )


# Two names are one field if a file has one place for them, and else two, which leave each
# other alone. These are the other names of a key, by kind of file: mostly its name in the
# file, which a scan by a release before 2.0.0 took.
#
# For an MP3 and a WAV:
NATIVE_NAMES = {
    "acoustid_fingerprint": ("Acoustid Fingerprint",),
    "acoustid_id": ("Acoustid Id",),
    "albumartist_credit": ("Album Artist Credit",),
    "albumartistsort": ("TSO2",),
    "albumdisambig": ("MusicBrainz Album Comment",),
    "albumsort": ("TSOA",),
    "artist_credit": ("Artist Credit",),
    "artistsort": ("TSOP",),
    "composersort": ("TSOC",),
    "discsubtitle": ("TSST",),
    "encodedby": ("TENC",),
    # The beets plugin and the Picard plugin each have their own name for it.
    "initialkey": ("key", "TKEY"),
    "key": ("initialkey", "TKEY"),
    "label": ("TPUB",),
    "language": ("TLAN",),
    "media": ("TMED",),
    "musicbrainz_albumartistid": ("MusicBrainz Album Artist Id",),
    "musicbrainz_releasegroupid": ("MusicBrainz Release Group Id",),
    "musicbrainz_releasetrackid": ("MusicBrainz Release Track Id",),
    "musicbrainz_workid": ("MusicBrainz Work Id",),
    "originaldate": ("TDOR", "TORY"),
    "releasecountry": ("MusicBrainz Album Release Country",),
    "releasestatus": ("MusicBrainz Album Status",),
    "releasetype": ("MusicBrainz Album Type",),
    "remixer": ("TPE4",),
    "subtitle": ("TIT3",),
    "titlesort": ("TSOT",),
}
# For an M4A: the same, without the names of frames.
M4A_NAMES = {
    key: tuple(name for name in names if not re.fullmatch("T[A-Z0-9]{3}", name))
    for key, names in NATIVE_NAMES.items()
}
# What a store made before 2.0.0 was finished has.
M4A_NAMES["encodedby"] = ("mp4:©too",)
# An MP3 has two places for this one, a `UFID` and a `TXXX`.
M4A_NAMES["musicbrainz_trackid"] = ("MusicBrainz Track Id",)
# For FLAC and Ogg:
VORBIS_NAMES = {"albumdisambig": ("MUSICBRAINZ_ALBUMCOMMENT",)}


# `str.lower` would also make a plain `k` of the sign for kelvin.
_ASCII_LOWER = str.maketrans(string.ascii_uppercase, string.ascii_lowercase)


def _folded(name):
    """``name`` as the mount takes it, and whether in any case. It takes that of a frame or an
    atom only as it is: ``tpub`` is a custom tag."""
    if re.fullmatch("T[A-Z0-9]{3}|mp4:.{4}", name):
        return name, False
    return name.translate(_ASCII_LOWER), True


def _names_by_name(table):
    """Each name in ``table``, folded -> all the names of its field, folded."""
    fields = {}
    for names in ((key, *others) for key, others in table.items()):
        for name in names:
            fields.setdefault(_folded(name), set()).update(map(_folded, names))
    return fields


_ID3_FIELDS = _names_by_name(NATIVE_NAMES)
_M4A_FIELDS = _names_by_name(M4A_NAMES)
_VORBIS_FIELDS = _names_by_name(VORBIS_NAMES)
# This is a place of its own, and does not replace the date. But beets writes the date to both,
# and reads this one first.
_M4A_FIELDS[_folded("originaldate")] = {_folded("ORIGINAL YEAR")}


def merge_tags(conn, track_id, managed_pairs, delete_keys):
    """Per-key replace of the plugin-managed text tags, leaving unmanaged text
    rows (the scan-seeded baseline) intact. ``managed_pairs`` is an ordered list
    of (key, value); every key it names is cleared and rewritten with contiguous
    ordinals. ``delete_keys`` names keys to clear without rewriting (tags the
    plugin previously managed and the user has now removed). Both deletes are
    scoped to ``value_blob IS NULL`` so scanner-written binary tags survive.

    Atomic via an internal savepoint (see ``_savepoint``): the per-key deletes
    and the rewrite either all land or none do, even on an autocommit
    connection. Raises :class:`TrackTooLarge`, and writes nothing, if the mount could not
    open the track with them and the tags that stay."""
    with _savepoint(conn, "musefs_merge_tags"):
        _merge_tags(conn, track_id, managed_pairs, delete_keys)
        _check_opens(conn, track_id)


def _merge_tags(conn, track_id, managed_pairs, delete_keys):
    by_key = {}
    for key, value in managed_pairs:
        by_key.setdefault(key, []).append(value)

    # Case-fold the key match: a scan seeds an unmapped tag in the file's
    # native case (e.g. Vorbis ``LABEL``) while the plugin canonicalises to
    # lowercase (``label``). Vorbis keys render case-insensitively, so an
    # exact-case delete would leave the scan row and render a duplicate (#407).
    cleared = set(by_key) | set(delete_keys or ())
    row = conn.execute("SELECT format FROM tracks WHERE id = ?", (track_id,)).fetchone()
    by_format = {"mp3": _ID3_FIELDS, "wav": _ID3_FIELDS, "m4a": _M4A_FIELDS}
    fields = by_format.get(row and row[0], _VORBIS_FIELDS)
    for name, in_any_case in {name for key in cleared for name in fields.get(_folded(key), ())}:
        same = "lower(key) = lower(?)" if in_any_case else "key = ?"
        conn.execute(
            f"DELETE FROM tags WHERE track_id = ? AND {same} AND value_blob IS NULL",
            (track_id, name),
        )
    for key in cleared:
        conn.execute(
            "DELETE FROM tags WHERE track_id = ? AND lower(key) = lower(?) AND value_blob IS NULL",
            (track_id, key),
        )

    rows = [
        (track_id, key, value, ordinal)
        for key, values in by_key.items()
        for ordinal, value in enumerate(values)
    ]
    conn.executemany(
        "INSERT INTO tags (track_id, key, value, ordinal) VALUES (?, ?, ?, ?)",
        rows,
    )


_EXT_MIME = {
    ".jpg": "image/jpeg",
    ".jpeg": "image/jpeg",
    ".png": "image/png",
    ".webp": "image/webp",
}


def sniff_mime(data, path):
    """Detect image mime from magic bytes, falling back to file extension."""
    if data[:3] == b"\xff\xd8\xff":
        return "image/jpeg"
    if data[:8] == b"\x89PNG\r\n\x1a\n":
        return "image/png"
    # WebP: 'RIFF' <4-byte size> 'WEBP'.
    if data[:4] == b"RIFF" and data[8:12] == b"WEBP":
        return "image/webp"
    ext = os.path.splitext(path)[1].lower()
    return _EXT_MIME.get(ext, "application/octet-stream")


_PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"
# The start-of-frame markers, which carry the frame's dimensions: every C0-CF
# except DHT (C4), JPG (C8) and DAC (CC), which share the range and do not.
_JPEG_SOF = frozenset((
    0xC0,
    0xC1,
    0xC2,
    0xC3,
    0xC5,
    0xC6,
    0xC7,
    0xC9,
    0xCA,
    0xCB,
    0xCD,
    0xCE,
    0xCF,
))
# Markers that stand alone, with no length field: RST0-RST7 and TEM.
_JPEG_STANDALONE = frozenset(range(0xD0, 0xD8)) | {0x01}
# PNG caps a dimension at 2**31 - 1; the same bound keeps a JPEG's inside the
# column's range.
_MAX_DIMENSION = 2**31 - 1


def image_dimensions(data):
    """``(width, height)`` from a PNG or JPEG header, or ``None``.

    Reads header bytes only, with no decoder and no dependency: PNG's ``IHDR``
    chunk, which the format requires to come first, and a JPEG's start-of-frame
    segment, found by walking the marker segments ahead of the image data.
    Anything else — WebP, an unrecognised format, a truncated or malformed
    header, a zero dimension — is ``None``, which is how ``track_art`` spells
    "not stated" (musefs #737). Bit depth and colour count are not read."""
    if data[:8] == _PNG_SIGNATURE:
        return _png_dimensions(data)
    if data[:2] == b"\xff\xd8":
        return _jpeg_dimensions(data)
    return None


def _checked_dimensions(width, height):
    if 0 < width <= _MAX_DIMENSION and 0 < height <= _MAX_DIMENSION:
        return (width, height)
    return None


def _png_dimensions(data):
    # Signature (8), then the IHDR chunk: length (4) = 13, type (4), width (4),
    # height (4), five more data bytes and the CRC (4), big-endian. Only a
    # complete chunk is read, so 33 bytes.
    if len(data) < 33 or data[8:12] != struct.pack(">I", 13) or data[12:16] != b"IHDR":
        return None
    width, height = struct.unpack(">II", data[16:24])
    return _checked_dimensions(width, height)


def _jpeg_dimensions(data):
    i = 2  # past SOI
    end = len(data)
    while i < end:
        if data[i] != 0xFF:
            return None
        # Any number of 0xFF fill bytes may precede a marker.
        while i < end and data[i] == 0xFF:
            i += 1
        if i >= end:
            return None
        marker = data[i]
        i += 1
        if marker in (0xD9, 0xDA):
            # End of image, or the image data itself: no frame header came first.
            return None
        if marker in _JPEG_STANDALONE:
            continue
        if i + 2 > end:
            return None
        (length,) = struct.unpack(">H", data[i : i + 2])
        if length < 2 or i + length > end:
            return None
        if marker in _JPEG_SOF:
            # Length (2), precision (1), height (2), width (2), component count
            # (1), then three bytes per component. A frame header that is not
            # exactly that long, or has no components, is malformed.
            if length < 8:
                return None
            components = data[i + 7]
            if components == 0 or length != 8 + 3 * components:
                return None
            height, width = struct.unpack(">HH", data[i + 3 : i + 7])
            return _checked_dimensions(width, height)
        i += length
    return None


def upsert_art(conn, data):
    """Content-address ``data`` by sha256 and return its art id, inserting only
    if new (mirrors musefs Db::upsert_art).

    The row is the bytes and nothing else. It used to carry the mime and the
    dimensions, which made the first writer of a given image choose them for
    every track that shared it — so they moved to ``track_art``, and this
    function lost the argument it could not honour: on a sha256 conflict the
    stored row was kept and the passed mime silently ignored.

    A conflict returns the row already filed under the digest, and a store is
    only content-addressed if that row holds these bytes. Nothing in the schema
    ties ``sha256`` to ``data``, so the conflicting row is compared with ``data``
    — in SQL, nothing re-hashed — and :class:`ArtDigestMismatch` is raised
    instead of returning an id that points at another image (musefs #724). A
    fresh insert needs no comparison: it just stored these bytes."""
    sha = hashlib.sha256(data).hexdigest()
    inserted = conn.execute(
        "INSERT INTO art (sha256, byte_len, data) VALUES (?, ?, ?) ON CONFLICT(sha256) DO NOTHING",
        (sha, len(data), data),
    ).rowcount
    art_id = conn.execute("SELECT id FROM art WHERE sha256 = ?", (sha,)).fetchone()[0]
    if inserted == 0:
        (holds_these_bytes,) = conn.execute(
            "SELECT data = ? FROM art WHERE id = ?", (data, art_id)
        ).fetchone()
        if not holds_these_bytes:
            raise ArtDigestMismatch(art_id, sha)
    return art_id


def replace_track_art(conn, track_id, arts):
    """Replace the track's art rows. ``arts`` is an ordered list of
    ``(art_id, picture_type, description, mime)`` or
    ``(art_id, picture_type, description, mime, width, height)``; each row's
    ``ordinal`` is its list index.

    ``mime`` describes *this* link, not the image bytes. From schema v4 it lives
    on ``track_art`` rather than ``art``, because two files can hold
    byte-identical art and declare it differently — and while ``art`` owned it,
    whichever file was ingested first chose it for every track sharing the blob.
    It is what musefs writes into the synthesized picture block, so a link
    without one serves an empty MIME type.

    ``width`` and ``height`` describe the embedding too, and a six-field row
    states them; ``None`` in either, or a four-field row, leaves it unset.
    :func:`image_dimensions` reads them from a PNG or JPEG header without
    decoding, which is how :func:`sync_one` fills them (musefs #737). ``depth``
    and ``colors`` are always left unset: unset is how both the FLAC picture
    block and musefs spell "not stated".

    Atomic via an internal savepoint (see ``_savepoint``): the DELETE and the
    re-insert either both land or neither does, even on an autocommit
    connection. Raises :class:`TrackTooLarge`, and writes nothing, if the mount could not
    open the track with them."""
    with _savepoint(conn, "musefs_replace_track_art"):
        _replace_track_art(conn, track_id, arts)
        _check_opens(conn, track_id)


def _replace_track_art(conn, track_id, arts):
    rows = [_track_art_row(track_id, i, art) for i, art in enumerate(arts)]
    conn.execute("DELETE FROM track_art WHERE track_id = ?", (track_id,))
    conn.executemany(
        "INSERT INTO track_art (track_id, art_id, picture_type, description, "
        "mime, width, height, ordinal) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        rows,
    )


def _track_art_row(track_id, ordinal, art):
    """One ``track_art`` insert from a four- or six-field ``replace_track_art``
    row."""
    if len(art) == 4:
        art_id, picture_type, description, mime = art
        width = height = None
    elif len(art) == 6:
        art_id, picture_type, description, mime, width, height = art
    else:
        # A 1.x three-field row lands here too: name the shape that is wanted,
        # rather than let an unpack fail on a count.
        raise ValueError(
            "replace_track_art rows are (art_id, picture_type, description, mime) "
            f"or (art_id, picture_type, description, mime, width, height); "
            f"got {len(art)} fields: {art!r}"
        )
    return (track_id, art_id, picture_type, description, mime, width, height, ordinal)
