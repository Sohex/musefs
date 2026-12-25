"""What people are told to run takes as many times as long on as many times the files
(#861). With the real ``musefs`` and a real beets library."""

import os
import time
from types import SimpleNamespace

import pytest

pytest.importorskip("beets")
from beets import config  # noqa: E402
from beets.library import Item, Library  # noqa: E402
from musefs_common import connect  # noqa: E402
from test_path_gate import (  # noqa: E402, F401 (used by itself)
    MINIMAL_FLAC,
    MUSEFS_BIN,
    require_binary,
)

from beetsplug.musefs import MusefsPlugin  # noqa: E402

pytestmark = pytest.mark.musefs_bin

FEW, TIMES, LEEWAY = 400, 8, 3
# What takes less than this on the smaller library counts as this.
LEAST = 0.2


def _times(root, files):
    music = root / "music"
    lib = Library(":memory:", str(music))
    album = []
    for n in range(files):
        path = music / f"{n // 10}" / f"{n}.flac"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(MINIMAL_FLAC + n.to_bytes(8, "big") * 8)
        tags = {"title": f"Song {n}", "album": f"Album {n // 10}", "albumartist": "All"}
        album.append(Item(path=os.fsencode(path), **tags))
        if n % 10 == 9:
            lib.add_album(album)
            album = []
    config["musefs"]["db"] = str(root / "musefs.db")
    config["musefs"]["bin"] = str(MUSEFS_BIN)
    plugin = MusefsPlugin()
    times = {}

    def step(what, *query, **options):
        asked = {"db": None, "dry_run": False, "restore_backing": False, "revalidate": False}
        start = time.monotonic()
        plugin._command(lib, SimpleNamespace(**{**asked, **options}), query)
        times[what] = time.monotonic() - start

    def titles():
        conn = connect(str(root / "musefs.db"))
        try:
            sql = "SELECT count(*) FROM tags WHERE key = 'title' AND value LIKE 'Song %'"
            return conn.execute(sql).fetchone()[0]
        finally:
            conn.close()

    step("sync")
    assert titles() == files
    step("sync -n", dry_run=True)
    # Every file is a target of its own.
    step("sync of a query", "albumartist:All")
    step("sync --restore-backing", restore_backing=True)
    step("--revalidate", revalidate=True)
    assert titles() == files
    # What `beet import` and `beet modify` end with.
    for item in lib.items():
        plugin._record(item)
    start = time.monotonic()
    plugin._reconcile_pending(lib)
    times["after an import"] = time.monotonic() - start
    return times


def test_no_command_takes_out_of_proportion_long_on_a_larger_library(tmp_path, capsys):
    few = _times(tmp_path / "few", FEW)
    many = _times(tmp_path / "many", FEW * TIMES)
    report = {what: (round(took, 2), round(many[what], 2)) for what, took in few.items()}
    with capsys.disabled():
        print(f"\n{FEW} and {FEW * TIMES} files: {report}")
    slow = [what for what in few if many[what] > max(few[what], LEAST) * TIMES * LEEWAY]
    assert not slow, report
