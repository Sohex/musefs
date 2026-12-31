from __future__ import annotations

import os
import shutil
import subprocess
import warnings
from pathlib import Path

import pytest
from musefs_common import connect, realpath_key, track_id_for_path

from musefs_lidarr.import_link import LinkMode
from musefs_lidarr.sync import SyncConfig, scan_if_enabled

pytestmark = pytest.mark.musefs_bin


def _newest_rs_mtime(repo_root):
    newest = 0.0
    for crate in ("musefs-db", "musefs-format", "musefs-core", "musefs-fuse", "musefs-cli"):
        src = repo_root / crate / "src"
        if src.exists():
            for rs in src.rglob("*.rs"):
                newest = max(newest, rs.stat().st_mtime)
    return newest


def _musefs_bin():
    repo_root = Path(__file__).resolve().parents[3]
    env_bin = os.environ.get("MUSEFS_BIN")
    if env_bin:
        musefs_bin = Path(env_bin)
    else:
        debug = repo_root / "target" / "debug" / "musefs"
        release = repo_root / "target" / "release" / "musefs"
        musefs_bin = debug if debug.exists() else release
    if not musefs_bin.exists():
        msg = "musefs binary not found; run `cargo build` or set MUSEFS_BIN"
        if os.environ.get("MUSEFS_REQUIRE_BIN"):
            pytest.fail(msg)
        pytest.skip(msg)
    if musefs_bin.stat().st_mtime < _newest_rs_mtime(repo_root):
        # This tier runs by default, so a stale binary is the common hazard
        # rather than a rare one: it is the only tier that sees the real schema,
        # and an old binary would pass against the shape it was built for.
        warnings.warn(
            f"{musefs_bin} is older than the musefs Rust sources; rebuild with "
            f"`cargo build` before trusting a pass.",
            stacklevel=2,
        )
    return musefs_bin


def _write_flac(path, frequency):
    if shutil.which("ffmpeg") is None:
        if os.environ.get("MUSEFS_REQUIRE_BIN"):
            pytest.fail("ffmpeg not installed")
        pytest.skip("ffmpeg not installed")
    subprocess.run(
        [
            "ffmpeg",
            "-f",
            "lavfi",
            "-i",
            f"sine=frequency={frequency}:duration=0.2",
            "-y",
            str(path),
        ],
        check=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )


@pytest.mark.parametrize("link", ["symlink", "hardlink"])
def test_linked_scan_matches_real_backing_path(tmp_path, link):
    """What the scanner stores for each `MUSEFS_LIDARR_LINK_MODE` is the key the
    plugin looks the track up by.

    A symlink resolves to its target, so the key is the download's path. A
    hardlink is a second name for the same inode, so it resolves to itself —
    and the inode, which is what makes the two names one file, is stored too.
    """
    musefs_bin = _musefs_bin()

    source = tmp_path / "download.flac"
    destination = tmp_path / "library" / "Artist" / "download.flac"
    db_path = tmp_path / "musefs.db"
    destination.parent.mkdir(parents=True)

    _write_flac(source, 440)
    if link == "symlink":
        destination.symlink_to(source)
        expected = realpath_key(source)
    else:
        os.link(source, destination)
        expected = realpath_key(destination)

    subprocess.run([str(musefs_bin), "scan", str(destination), "--db", str(db_path)], check=True)

    conn = connect(str(db_path))
    try:
        rows = conn.execute("SELECT id, backing_path, backing_ino FROM tracks").fetchall()
        assert len(rows) == 1
        track_id, raw, ino = rows[0]
        # The raw column, not a decoded rendering of it: `backing_path` is a BLOB
        # holding the filesystem's bytes from schema v4 on (#680).
        assert isinstance(raw, bytes)
        assert raw == os.fsencode(expected)
        # And the plugin's own lookup direction finds that row.
        assert track_id_for_path(conn, expected) == track_id
    finally:
        conn.close()
    # Stored as the two's-complement bit pattern of `st_ino` (#674).
    assert ino % 2**64 == source.stat().st_ino


def test_autoscan_re_probes_a_file_an_upgrade_replaced(tmp_path):
    """In hardlink mode an upgrade puts a new file under a path the store has.
    A plain ``scan`` leaves the row alone, and the mount refuses a file that no
    longer matches it, so the sync has to re-probe it."""
    config = SyncConfig(
        db_path=str(tmp_path / "musefs.db"),
        link_mode=LinkMode.HARDLINK,
        musefs_bin=str(_musefs_bin()),
    )
    entry = tmp_path / "library" / "01.flac"
    entry.parent.mkdir()

    def stored():
        conn = connect(config.db_path)
        try:
            return conn.execute(
                "SELECT id, backing_mtime_ns, backing_ctime_ns, backing_ino FROM tracks"
            ).fetchall()
        finally:
            conn.close()

    def on_disk():
        st = entry.stat()
        return (st.st_mtime_ns, st.st_ctime_ns, st.st_ino)

    ids = []
    for name, frequency in (("first.flac", 440), ("second.flac", 880)):
        download = tmp_path / name
        _write_flac(download, frequency)
        entry.unlink(missing_ok=True)
        os.link(download, entry)
        scan_if_enabled(config=config, paths=[str(entry)])
        ((track_id, mtime, ctime, ino),) = stored()
        assert (mtime, ctime, ino % 2**64) == on_disk()
        ids.append(track_id)
    assert ids[0] == ids[1], "the row, and the tags on it, are kept"
