from __future__ import annotations

import os
from dataclasses import dataclass, field
from enum import Enum

from .env import lidarr_get


class EventType(Enum):
    TEST = "Test"
    ALBUM_DOWNLOAD = "AlbumDownload"
    RENAME = "Rename"
    TRACK_RETAG = "TrackRetag"
    ARTIST_DELETED = "ArtistDeleted"
    ALBUM_DELETED = "AlbumDeleted"
    UNSUPPORTED = "Unsupported"


@dataclass(frozen=True)
class LidarrEvent:
    event_type: EventType
    raw_type: str
    paths: list[str] = field(default_factory=list)
    previous_paths: list[str] = field(default_factory=list)
    artist_id: int | None = None
    album_id: int | None = None
    album_mbid: str | None = None
    artist_mbid: str | None = None
    deleted_files: bool = False


def split_paths(value: str | None) -> list[str]:
    if not value:
        return []
    return [part for part in value.split("|") if part]


def _int_or_none(value: str | None) -> int | None:
    if not value:
        return None
    try:
        return int(value)
    except ValueError:
        return None


def _text_or_none(value: str | None) -> str | None:
    if value is None:
        return None
    value = value.strip()
    return value or None


def _is_true(value: str | None) -> bool:
    """Only what says so for certain."""
    return (value or "").strip().lower() == "true"


def parse_event(environ: dict[str, str] | None = None) -> LidarrEvent:
    env = os.environ if environ is None else environ
    raw = lidarr_get(env, "Lidarr_EventType", "")

    if raw == EventType.TEST.value:
        event_type = EventType.TEST
    elif raw == EventType.ALBUM_DOWNLOAD.value:
        event_type = EventType.ALBUM_DOWNLOAD
    elif raw == EventType.RENAME.value:
        event_type = EventType.RENAME
    elif raw == EventType.TRACK_RETAG.value:
        event_type = EventType.TRACK_RETAG
    elif raw == EventType.ARTIST_DELETED.value:
        event_type = EventType.ARTIST_DELETED
    elif raw == EventType.ALBUM_DELETED.value:
        event_type = EventType.ALBUM_DELETED
    else:
        event_type = EventType.UNSUPPORTED

    paths = []
    previous_paths = []
    if event_type is EventType.ALBUM_DOWNLOAD:
        paths = split_paths(lidarr_get(env, "Lidarr_AddedTrackPaths"))
    elif event_type is EventType.RENAME:
        paths = split_paths(lidarr_get(env, "Lidarr_TrackFile_Paths"))
        previous_paths = split_paths(lidarr_get(env, "Lidarr_TrackFile_PreviousPaths"))

    return LidarrEvent(
        event_type=event_type,
        raw_type=raw,
        paths=paths,
        previous_paths=previous_paths,
        artist_id=_int_or_none(lidarr_get(env, "Lidarr_Artist_Id")),
        album_id=_int_or_none(lidarr_get(env, "Lidarr_Album_Id")),
        album_mbid=_text_or_none(lidarr_get(env, "Lidarr_Album_MBId")),
        artist_mbid=_text_or_none(lidarr_get(env, "Lidarr_Artist_MBId")),
        # Of an album too, whatever the name says.
        deleted_files=_is_true(lidarr_get(env, "Lidarr_Artist_DeletedFiles")),
    )
