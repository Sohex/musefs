"""A sync of a selection takes as many times as long on as many times the files (#861).
With the real ``musefs``, and without Picard: what a sync runs is all in ``_common``."""

import time

import pytest
from test_path_gate import (  # noqa: F401 (used by itself)
    MINIMAL_FLAC,
    MUSEFS_BIN,
    require_binary,
)

from musefs._common import Record, connect, realpath_key, run_scan, sync_files

pytestmark = pytest.mark.musefs_bin

FEW, TIMES, LEEWAY = 400, 8, 3
# What takes less than this on the smaller library counts as this.
LEAST = 0.2


def _time(root, files):
    paths = []
    for n in range(files):
        path = root / "music" / f"{n // 10}" / f"{n}.flac"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(MINIMAL_FLAC + n.to_bytes(8, "big") * 8)
        paths.append(str(path))
    db = str(root / "musefs.db")
    start = time.monotonic()
    # As the plugin does it: every file is a target of its own.
    for revalidate in (False, True):
        run_scan(str(MUSEFS_BIN), db, paths, revalidate=revalidate)
    conn = connect(db)
    try:
        tags = [("album", "All"), ("artist", "Everybody")]
        records = [Record(key=realpath_key(path), pairs=[*tags, ("title", path)]) for path in paths]
        assert sync_files(conn, records).synced == files
        conn.commit()
    finally:
        conn.close()
    return time.monotonic() - start


def test_a_sync_does_not_take_out_of_proportion_long_on_more_files(tmp_path):
    few, many = _time(tmp_path / "few", FEW), _time(tmp_path / "many", FEW * TIMES)
    assert many <= max(few, LEAST) * TIMES * LEEWAY, (few, many)
    print(few, many)
