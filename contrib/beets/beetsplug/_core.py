"""beets-specific mapping for the musefs sync plugin: no beets imports here.

The shared store/scan/sync contract lives in the ``musefs_common`` package
(python-musefs); this module only maps beets items to musefs tag pairs and reads
album cover art into ``Record``s. ``musefs.py`` holds the BeetsPlugin adapter.
"""

import json
import os

from musefs_common import (
    MAX_ART_BYTES,
    ArtImage,
    Record,
    path_value,
    realpath_key,
    sniff_mime,
)

MANAGED_FLEXATTR = "musefs_managed_keys"
# Where the releases before 2.0.0 kept theirs, in a form that does not tell from this one.
OLD_MANAGED_FLEXATTR = "musefs_managed"
# An M4A states the type of a cover as a number, and has none for WebP and most others. musefs
# serves those as JPEG, which a player then cannot decode. beets embeds only these two.
M4A_COVER_TYPES = ("image/jpeg", "image/png")


def new_and_changed(conn, files, folder):
    """Those of ``files`` that the store has no track for, and those outside ``folder`` that are
    not as the store has them. One in the folder is not looked at: musefs compares it itself.

    By real paths, which is how musefs stores them, so a link in the folder that leads out of
    it is outside. Of several names of one file, the first is taken."""
    named = {}
    for path in files:
        named.setdefault(realpath_key(path), path)
    stored = {
        path_value(path): stamp
        for path, *stamp in conn.execute(
            "SELECT backing_path, backing_ino, backing_size, backing_mtime_ns, backing_ctime_ns "
            "FROM tracks"
        )
    }
    inside = os.path.join(realpath_key(folder), "")
    new = [path for key, path in named.items() if key not in stored]
    changed = [
        path
        for key, path in named.items()
        if key in stored and not key.startswith(inside) and not is_as_stored(key, *stored[key])
    ]
    return new, changed


def is_as_stored(path, inode, *known):
    """Whether the file at ``path`` is the one that a track was made from, by the rule that the
    mount goes by: ``BackingStamp::matches_live`` in musefs-core. If this says so of one that
    has changed, its track stays stale. One that cannot be looked at is not."""
    try:
        now = os.stat(path)
    except OSError:
        return False
    # The store has the 64 bits of an inode as a signed number, and 0 for one not recorded.
    signed = now.st_ino - (1 << 64) if now.st_ino >> 63 else now.st_ino
    return known == (now.st_size, now.st_mtime_ns, now.st_ctime_ns) and inode in (0, signed)


def _fold(key):
    """``key`` as the store compares it: without regard to the case of ASCII letters."""
    return key.encode("utf-8", "surrogateescape").lower()


def read_managed(item, extra_fields=None):
    """The keys that the plugin has written for ``item``, and whether that is all of them.

    A sync deletes by these. It is not all if there is a list from before 2.0.0 that can be
    read in two ways, or in none: its keys were joined by commas, which a key can have in it,
    and part of one can be the name of a tag that something else wrote (#848)."""
    try:
        keys = json.loads(getattr(item, MANAGED_FLEXATTR, None) or "[]")
    except ValueError:
        keys = None
    if not isinstance(keys, list) or not all(isinstance(key, str) for key in keys):
        return [], False  # someone else changed it
    raw = getattr(item, OLD_MANAGED_FLEXATTR, None)
    if not raw:
        return keys, True
    old = _split_old_list(str(raw), _old_keys(item), set((extra_fields or {}).values()))
    return sorted({*keys, *(old or ())}), old is not None


def _split_old_list(raw, own, mapped):
    """The keys that joined by commas are ``raw``, or None unless there is one answer. Each is
    in ``own`` or in ``mapped``, and they were sorted, without any twice."""
    names = raw.split(",")
    lengths = {1} | {key.count(",") + 1 for key in mapped}
    # For each place in the list, the keys that can end there: in how many ways, of which more
    # than two are two, and with which key before.
    ends = [{} for _ in range(len(names) + 1)]
    ends[0][""] = 1, None
    for start, before in enumerate(ends):
        for end in (start + n for n in lengths if before and start + n <= len(names)):
            key = ",".join(names[start:end])
            fits = [last for last in before if start == 0 or last < key]
            if fits and (key in own or key in mapped):
                ends[end][key] = min(2, sum(before[last][0] for last in fits)), fits[0]
    if sum(ways for ways, _ in ends[-1].values()) != 1:
        return None
    keys, end = [], len(names)
    (key,) = ends[-1]
    while end:
        keys.append(key)
        end, key = end - key.count(",") - 1, ends[end][key][1]
    return keys[::-1]


def _old_keys(item):
    """Every key that a release before 2.0.0 wrote for a beets field, and no other. By the
    tables of that time: what they say must not change with those of today."""
    fields = set(getattr(item, "_media_tag_fields", ())) | set(FALLBACK_TAG_FIELDS)
    # Beets of that time had some that it now has only as a list, or not at all.
    fields |= set(_OLD_TWINS.values()) | set(_OLD_RENAME)
    fields -= {"year", "month", "day"}
    # A list went under the name of its singular, but for these three.
    fields -= set(_OLD_TWINS)
    keys = {_OLD_RENAME.get(field, field.lower()) for field in fields - {"albumtype"}}
    # 1.0.0 did not rename the first three. `albumtype` got its name with 2.0.0.
    return keys | {"artist_sort", "albumartist_sort", "comp", "albumtype", "date", "beets_path"}


def format_managed(keys):
    """Serialize a managed key set: JSON, sorted, without duplicates."""
    return json.dumps(sorted(set(keys)), ensure_ascii=False)


def persist_managed(writes):
    """Persist each ``(item, managed_keys)`` pair into the beets DB via
    ``item.store()``. Never calls ``item.write()`` — that writes the audio file and
    fires ``after_write``, which would re-enter the plugin's reconcile loop."""
    for item, keys in writes:
        item[MANAGED_FLEXATTR] = format_managed(keys)
        if getattr(item, OLD_MANAGED_FLEXATTR, None):
            item[OLD_MANAGED_FLEXATTR] = ""
        item.store()


# beets field name -> canonical musefs (Vorbis-lowercase) key, where they differ.
RENAME = {
    "track": "tracknumber",
    "disc": "discnumber",
    "comments": "comment",
    "rg_track_gain": "replaygain_track_gain",
    "rg_album_gain": "replaygain_album_gain",
    "rg_track_peak": "replaygain_track_peak",
    "rg_album_peak": "replaygain_album_peak",
    "mb_trackid": "musicbrainz_trackid",
    "mb_albumid": "musicbrainz_albumid",
    "mb_artistid": "musicbrainz_artistid",
    "mb_albumartistid": "musicbrainz_albumartistid",
    "mb_releasegroupid": "musicbrainz_releasegroupid",
    "mb_releasetrackid": "musicbrainz_releasetrackid",
    "mb_workid": "musicbrainz_workid",
    "artist_sort": "artistsort",
    "albumartist_sort": "albumartistsort",
    "comp": "compilation",
    "albumtype": "releasetype",
    "albumstatus": "releasestatus",
    "catalognum": "catalognumber",
    "composer_sort": "composersort",
    "country": "releasecountry",
    "disctitle": "discsubtitle",
    "encoder": "encodedby",
    "initial_key": "initialkey",
}

# plural beets list field -> the singular beets field it shares a tag with. The
# plural wins when present; both resolve to one output key (via RENAME above) and
# are emitted once so a value is never written twice.
TWINS = {
    "genres": "genre",
    "composers": "composer",
    "lyricists": "lyricist",
    "arrangers": "arranger",
    "remixers": "remixer",
    "mb_artistids": "mb_artistid",
    "mb_albumartistids": "mb_albumartistid",
    "albumtypes": "albumtype",
}

# Lists with a tag of their own. The singular is another tag, with all of them in one text:
# "A feat. B".
OWN_LISTS = {
    "artists",
    "albumartists",
    "artists_sort",
    "albumartists_sort",
    "artists_credit",
    "albumartists_credit",
}

# RENAME and TWINS as the releases before 2.0.0 had them, to read the lists of keys that they
# left. These are a record, and do not change.
_OLD_RENAME = {
    "track": "tracknumber",
    "disc": "discnumber",
    "comments": "comment",
    "rg_track_gain": "replaygain_track_gain",
    "rg_album_gain": "replaygain_album_gain",
    "rg_track_peak": "replaygain_track_peak",
    "rg_album_peak": "replaygain_album_peak",
    "mb_trackid": "musicbrainz_trackid",
    "mb_albumid": "musicbrainz_albumid",
    "mb_artistid": "musicbrainz_artistid",
    "mb_albumartistid": "musicbrainz_albumartistid",
    "mb_releasegroupid": "musicbrainz_releasegroupid",
    "mb_releasetrackid": "musicbrainz_releasetrackid",
    "mb_workid": "musicbrainz_workid",
    "artist_sort": "artistsort",
    "albumartist_sort": "albumartistsort",
    "comp": "compilation",
    "albumtype": "releasetype",
}
_OLD_TWINS = {
    "artists": "artist",
    "albumartists": "albumartist",
    "genres": "genre",
    "composers": "composer",
    "lyricists": "lyricist",
    "arrangers": "arranger",
    "remixers": "remixer",
    "artists_sort": "artist_sort",
    "albumartists_sort": "albumartist_sort",
    "artists_credit": "artist_credit",
    "albumartists_credit": "albumartist_credit",
}

# Assembled into `date` and `originaldate`; emitted under their own names only by `fields:`.
_DATE_PARTS = ("year", "month", "day", "original_year", "original_month", "original_day")

# Output keys dropped when their numeric value is zero, because beets uses 0 as
# the "unset" sentinel for these integer fields, so a stored 0 is noise rather
# than a real value. `comp` is a 0/1 int, so this covers both its int and bool
# forms. (ReplayGain is exempt — beets defaults it to None, not 0.0, so a stored
# 0.00 dB is a real measured value and must survive.)
_DROP_IF_ZERO = {
    "tracknumber",
    "discnumber",
    "tracktotal",
    "disctotal",
    "compilation",
    "bpm",
}

# Used when an item has no _media_tag_fields (older beets / non-beets test stubs).
FALLBACK_TAG_FIELDS = (
    "title",
    "artist",
    "artists",
    "albumartist",
    "albumartists",
    "album",
    "genre",
    "genres",
    "composer",
    "composers",
    "track",
    "disc",
    "year",
    "month",
    "day",
)


def _fmt_db(value):
    return f"{float(value):.2f} dB"


def _fmt_peak(value):
    return f"{float(value):.6f}"


def _fmt_r128(value):
    # As beets writes it: in 256ths of a decibel.
    return str(round(float(value) * 256))


# Per-output-key value formatters: the explicit exceptions to default stringify.
FORMATTERS = {
    "replaygain_track_gain": _fmt_db,
    "replaygain_album_gain": _fmt_db,
    "replaygain_track_peak": _fmt_peak,
    "replaygain_album_peak": _fmt_peak,
    "r128_track_gain": _fmt_r128,
    "r128_album_gain": _fmt_r128,
}


def _output_key(field):
    """beets field name -> canonical musefs store key (collapse twin, then rename)."""
    base = TWINS.get(field, field)
    return RENAME.get(base, base.lower())


def _stringify(value, output_key):
    """Render one beets value to a store string. Formatter exceptions first, then
    the default: bool -> '1'/'0', integral float -> no trailing '.0', int -> str,
    else str().strip()."""
    formatter = FORMATTERS.get(output_key)
    if formatter is not None:
        return formatter(value)
    if isinstance(value, bool):
        return "1" if value else "0"
    if isinstance(value, float):
        return str(int(value)) if value.is_integer() else str(value)
    if isinstance(value, int):
        return str(value)
    return str(value).strip()


def _iter_values(value):
    """A beets field value as a list of raw (un-stringified) elements."""
    if value is None:
        return []
    return list(value) if isinstance(value, (list, tuple)) else [value]


def _is_zero(text):
    try:
        return float(text) == 0.0
    except ValueError:
        return False


def _to_int(value):
    """Coerce a beets field to int, tolerating None and non-numeric strings
    (e.g. a malformed ``"1/12"`` track-of-total) so a bad tag can't abort sync."""
    try:
        return int(value or 0)
    except (ValueError, TypeError):
        return 0


def _format_date(item, prefix=""):
    """The date in ``year``, ``month`` and ``day``, as far as it is known."""
    year, month, day = (
        _to_int(getattr(item, prefix + part, 0)) for part in ("year", "month", "day")
    )
    if not year:
        return None
    if not month:
        return f"{year:04d}"
    return f"{year:04d}-{month:02d}" + (f"-{day:02d}" if day else "")


def _is_mp4(item):
    path = os.fsdecode(getattr(item, "path", None) or "")
    return path.lower().endswith((".m4a", ".m4b", ".mp4"))


def map_fields(item, extra_fields=None):
    """Map a beets item to a list of (musefs_key, value) pairs covering every tag
    beets writes to a file (``item._media_tag_fields``), renamed to canonical
    keys, multi-values expanded, file facts excluded automatically. ``extra_fields``
    (the ``fields:`` config) is a final ``beets_field -> store_key`` override layer. It
    wins over a key that differs only in letter case, since a file would have both."""
    field_names = list(getattr(item, "_media_tag_fields", FALLBACK_TAG_FIELDS))
    # Process plural twins before singulars so the plural list wins its key.
    ordered = sorted(field_names, key=lambda f: (f not in TWINS, f))

    emitted = {}  # output_key -> list[str], insertion-ordered
    for field in ordered:
        if field in _DATE_PARTS:
            continue
        key = _output_key(field)
        if key in emitted:
            continue  # already claimed (plural beat singular, or a duplicate)
        values = []
        for raw in _iter_values(getattr(item, field, None)):
            if raw is None:
                continue
            if isinstance(raw, str) and not raw.strip():
                continue
            if isinstance(raw, bool) and not raw:
                continue  # comp=False etc. carry no info -> drop
            text = _stringify(raw, key)
            if not text:
                continue
            if key in _DROP_IF_ZERO and _is_zero(text):
                continue
            values.append(text)
        if values:
            emitted[key] = values

    for key, prefix in (("date", ""), ("originaldate", "original_")):
        date = _format_date(item, prefix)
        if date:
            emitted.setdefault(key, [date])

    # The one tag for which beets has another name in an M4A than elsewhere.
    if "remixer" in emitted and _is_mp4(item):
        emitted["REMIXERS"] = emitted.pop("remixer")

    if extra_fields:
        for beets_field, store_key in extra_fields.items():
            values = []
            for raw in _iter_values(getattr(item, beets_field, None)):
                if raw is None or (isinstance(raw, str) and not raw.strip()):
                    continue
                if beets_field in _DATE_PARTS and not _to_int(raw):
                    continue  # not known
                values.append(_stringify(raw, store_key))
            if values:
                for key in [k for k in emitted if _fold(k) == _fold(store_key)]:
                    del emitted[key]
                emitted[store_key] = values  # override (last wins)

    return [(key, value) for key, values in emitted.items() for value in values]


def _album_art_path(item):
    """Return the album cover path (bytes/str) for an item, or None."""
    get_album = getattr(item, "get_album", None)
    album = get_album() if get_album else None
    if album is None:
        return None
    artpath = getattr(album, "artpath", None)
    return artpath or None


def _too_large(size):
    """What to say of a cover of ``size`` bytes. The size is rounded up and the limit down,
    so that they never look the same."""
    mib = 1024 * 1024
    size, limit = -(-size * 10 // mib) / 10, MAX_ART_BYTES * 10 // mib / 10
    return (
        f"is too large ({size} MiB, the limit is {limit} MiB) and was left out. `maxwidth` "
        f"under `fetchart` has beets make covers it fetches smaller"
    )


def _read_album_art(item, cache, skipped):
    """Return ``(path, data, mime)`` for the item's album cover, the path being the
    canonical one that was read, or None. Reads each distinct cover once (cached by
    realpath). An unreadable or over-cap cover is cached as None, and ``skipped`` gets
    its path with the reason.

    Also size-capped here (not only in sync_one) so a shared over-cap cover is
    counted once per distinct file — the double enforcement is intentional, not
    dead code."""
    artpath = _album_art_path(item)
    if not artpath:
        return None
    key = realpath_key(artpath)
    if key in cache:
        return cache[key]
    # `key` is the canonical path itself now, not a lossy rendering of it
    # (#680), so it opens the file directly — there is no second realpath to
    # keep in step with it.
    try:
        with open(key, "rb") as fh:
            data = fh.read()
    except OSError as exc:
        skipped[key] = f"can't be read ({exc.strerror or exc}) and was left out"
        cache[key] = None
        return None
    if len(data) > MAX_ART_BYTES:
        skipped[key] = _too_large(len(data))
        cache[key] = None
        return None
    art = (key, data, sniff_mime(data, key))
    cache[key] = art
    return art


def _fits(mime, track):
    """Whether the file at ``track`` can hold a cover of the type ``mime``."""
    return mime in M4A_COVER_TYPES or not track.lower().endswith((".m4a", ".m4b"))


def _computed_path(item):
    """Beets' library-relative path for ``item``, decoded to a SQLite-safe str
    with the file extension removed (musefs re-appends it at render time).

    This one *stays* lossy, and deliberately: it is a template value written to
    a ``TEXT`` tag column, not a path used to find a file. It names no row and
    opens nothing, so `U+FFFD` for an undecodable byte is the right answer —
    unlike `realpath_key`, which had to stop doing that once the store began
    holding real path bytes (#680). Returns "" when beets yields no usable path.
    """
    raw = item.destination(relative_to_libdir=True)
    decoded = os.fsdecode(raw)
    safe = decoded.encode("utf-8", "surrogateescape").decode("utf-8", "replace")
    return os.path.splitext(safe)[0].lstrip("/")


def _computed_path_or_skip(item, log):
    """``_computed_path`` guarded so a bad destination never aborts a sync.

    Returns "" (skip the tag) on any failure, warning through ``log`` if given.
    """
    try:
        return _computed_path(item)
    except Exception as exc:
        if log is not None:
            # beets' plugin logger is a StrFormatLogger ({}-style, not %-style).
            log.warning("musefs: skipping beets_path for {!r}: {}", item.path, exc)
        return ""


def build_records(
    items, *, fields=None, stats, write_path=True, restored=(), log=None, skipped_covers=None
):
    """Build ``Record``s for beets items and the parallel managed-key writes.

    Returns ``(records, managed_writes)`` where ``managed_writes`` is a list of
    ``(item, managed_keys)`` the caller persists *after a successful commit* via
    ``persist_managed``, leaving out any whose record was not written.

    ``musefs_managed_keys`` is an *accumulating* set (keys ever managed): each record's
    ``delete_keys`` is ``prev - keys(M)`` and the persisted set is the union
    ``prev | keys(M)``, so a key dropped from M stays a tombstone and keeps getting
    re-deleted on every sync until it re-enters M. For an item whose path is in
    ``restored``, whose own tags are back in the store, no keys are deleted and the set is
    reset to ``keys(M)`` (tombstones forgotten), so that they stay visible.

    A cover that is too large or cannot be read is left out, and so is one that an M4A cannot
    hold, of that record. The dict ``skipped_covers`` gets the path of each such cover with the
    reason, to be read after the path, and it counts once in ``stats.skipped_art``."""
    records = []
    unclear = 0
    managed_writes = []
    art_cache = {}
    skipped = {}
    for item in items:
        cover = _read_album_art(item, art_cache, skipped)
        pairs = map_fields(item, fields)
        if write_path:
            path = _computed_path_or_skip(item, log)
            # A field mapped to this key wins, as over any other.
            if path and all(_fold(key) != _fold("beets_path") for key, _ in pairs):
                pairs.append(("beets_path", path))
        keys_now = {key for key, _ in pairs}
        prev, clear = read_managed(item, fields)
        prev = set(prev)
        unclear += not clear
        if os.fsdecode(item.path) in restored:
            delete_keys = []
            managed = sorted(keys_now)
        else:
            written = {_fold(key) for key in keys_now}
            delete_keys = sorted(key for key in prev if _fold(key) not in written)
            managed = sorted(prev | keys_now)
        key = realpath_key(item.path)
        art = None
        if cover:
            cover_path, data, mime = cover
            if _fits(mime, key):
                art = [ArtImage(data, mime)]
            else:
                # No art in the record leaves the pictures that the store has.
                skipped[cover_path] = (
                    "is neither JPEG nor PNG, so M4A tracks keep the pictures they had. "
                    "`cover_format: JPEG` under `fetchart` has beets convert the covers it fetches"
                )
        records.append(
            Record(
                key=key,
                pairs=pairs,
                art=art,
                delete_keys=delete_keys,
            )
        )
        managed_writes.append((item, managed))
    stats.skipped_art += len(skipped)
    if skipped_covers is not None:
        skipped_covers.update(skipped)
    if unclear and log is not None:
        log.warning(
            "musefs: the list of the tags that the plugin wrote is not clear for {} track(s), "
            "mostly one from before 2.0.0, so nothing is deleted by it",
            unclear,
        )
    return records, managed_writes
