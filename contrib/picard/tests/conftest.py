import os
import sqlite3
import time

import pytest

from musefs._common import connect as musefs_connect
from musefs._common import path_param
from musefs._common.schema import SCHEMA_SQL

# Minimal valid JPEG header + padding; used as fake cover-art bytes in tests.
JPEG = b"\xff\xd8\xff\xe0" + b"\x00" * 32


@pytest.fixture
def db_path(tmp_path):
    """A temp musefs DB with the full schema applied."""
    path = tmp_path / "musefs.db"
    conn = sqlite3.connect(str(path))
    conn.executescript(SCHEMA_SQL)
    conn.commit()
    conn.close()
    return str(path)


def insert_track(conn, backing_path, fmt="flac"):
    """Insert a minimal track row (as `musefs scan` would) and return its id."""
    now = int(time.time())
    cur = conn.execute(
        "INSERT INTO tracks (backing_path, format, audio_offset, audio_length, "
        "backing_size, backing_mtime_ns, updated_at) VALUES (?, ?, 0, 0, 0, 0, ?)",
        (path_param(backing_path), fmt, now),
    )
    return cur.lastrowid


@pytest.fixture
def make_track(db_path):
    """Return a helper that inserts a track row and returns its id."""

    def _make(backing_path, fmt="flac"):
        conn = musefs_connect(db_path)
        try:
            tid = insert_track(conn, backing_path, fmt)
            conn.commit()
            return tid
        finally:
            conn.close()

    return _make


class FakeImage:
    """Stand-in for a Picard CoverArtImage: is_front_image() + data + mimetype
    (+ optional maintype / comment / can_be_saved_to_tags)."""

    def __init__(
        self,
        data,
        mimetype,
        front=True,
        maintype=None,
        comment="",
        can_be_saved_to_tags=True,
    ):
        self.data = data
        self.mimetype = mimetype
        self._front = front
        if maintype is not None:
            self.maintype = maintype  # absent attribute exercises the fallback
        self.comment = comment
        self.can_be_saved_to_tags = can_be_saved_to_tags

    def is_front_image(self):
        return self._front


class FakeMetadata:
    """Stand-in for Picard's Metadata: getall() + images."""

    def __init__(self, images=(), **tags):
        self._tags = {k: (v if isinstance(v, list) else [v]) for k, v in tags.items()}
        self.images = list(images)

    def getall(self, key):
        return self._tags.get(key, [])

    def rawitems(self):
        return self._tags.items()


@pytest.fixture
def fake_metadata():
    return FakeMetadata  # the class; call it directly in tests


@pytest.fixture
def fake_image():
    return FakeImage  # the class; call it directly in tests


def pytest_configure(config):
    """The tests against Picard skip where it is missing. ``MUSEFS_REQUIRE_PICARD``
    names the major version that has to be there, so a CI job cannot skip them all."""
    wanted = os.environ.get("MUSEFS_REQUIRE_PICARD")
    if not wanted:
        return
    import pytestqt  # noqa: F401
    from picard import PICARD_VERSION

    if str(PICARD_VERSION[0]) != wanted:
        raise pytest.UsageError(f"these tests need Picard {wanted}, not {PICARD_VERSION}")


@pytest.fixture
def plugin(qapp, tmp_path, monkeypatch):
    """The plugin module, registered with whichever Picard is installed over a
    temporary config, and ``settings``: where that Picard keeps the plugin's options."""
    from pathlib import Path
    from types import SimpleNamespace

    from picard import config

    import musefs

    config.setup_config(qapp, str(tmp_path / "picard.ini"))
    if musefs._PICARD == 2:
        return SimpleNamespace(module=musefs, settings=config.setting)

    from picard.plugin3.api import PluginApi
    from picard.plugin3.manifest import PluginManifest
    from picard.tagger import Tagger

    monkeypatch.setattr(Tagger, "_Tagger__instance", qapp, raising=False)
    folder = Path(musefs.__file__).parent
    with open(folder / "MANIFEST.toml", "rb") as f:
        manifest = PluginManifest("musefs", f)
    assert manifest.validate() == []
    api = PluginApi(manifest, qapp, musefs, folder)
    musefs.enable(api)
    return SimpleNamespace(module=musefs, settings=api.plugin_config)


class FakeFile:
    """Stand-in for a Picard File: .filename + .metadata, and iterfiles()
    yields itself (matching how _resolved_files walks a selection)."""

    def __init__(self, filename, metadata):
        self.filename = filename
        self.metadata = metadata

    def iterfiles(self):
        return [self]


@pytest.fixture
def fake_file():
    return FakeFile  # the class; call it directly in tests
